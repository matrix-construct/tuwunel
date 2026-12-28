#![allow(clippy::arithmetic_side_effects)]

//! Tests peer failure classification, persistence, and retry backoff.
//!
//! The cases cover legacy and timestamped rows, class selection, grace tiers,
//! delay curves, deadlines, and saturation.

mod lookup;
mod streak;

use std::{
	io::{Error as IoError, ErrorKind::Interrupted},
	net::{TcpListener, UdpSocket},
	sync::{Arc, LazyLock, atomic::Ordering},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures::StreamExt;
use http::{Response, StatusCode};
use reqwest::{Request, Url};
use ruma::{
	OwnedEventId, OwnedServerName, ServerName,
	api::{
		EndpointError,
		error::{Error as RumaError, ErrorBody},
		federation::{
			discovery::get_server_version::v1::Request as VersionRequest,
			event::get_event::v1::Request as EventRequest,
		},
	},
};
use serde_json::Value;
use tokio::time::timeout;
use tuwunel_core::{
	Error, Result,
	config::Figment,
	err,
	utils::{
		stream::ReadyExt,
		time::{now_secs, timepoint_from_now},
	},
};

use super::peer::{
	Backoff, Classification, MAX_BACKOFF, ShouldAttempt, attempt_verdict, classify,
	classify_error, failure_row, failure_secs, fold_streak, is_content_rejection,
	retry_until_secs,
};
use crate::{
	resolver::{cache::CachedDest, fed::FedDest},
	test_utils::{Fixture, fixture},
};

#[tokio::test]
async fn final_url_guard_checks_typed_ipv4_and_ipv6_literals() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	for url in [
		"https://0.0.0.0:8448/_matrix/federation/v1/version",
		"https://[::]:8448/_matrix/federation/v1/version",
		"https://[::ffff:127.0.0.1]:8448/_matrix/federation/v1/version",
	] {
		let url = Url::parse(url).expect("test URL parses");
		let error = fixture
			.services
			.federation
			.validate_url(&url)
			.expect_err("default-denied literal is rejected");

		assert!(
			error
				.to_string()
				.contains("Not allowed to send requests to this IP")
		);
	}

	for url in [
		"https://8.8.8.8:8448/_matrix/federation/v1/version",
		"https://[2001:4860:4860::8888]:8448/_matrix/federation/v1/version",
		"https://remote.example:8448/_matrix/federation/v1/version",
	] {
		let url = Url::parse(url).expect("test URL parses");

		fixture.services.federation.validate_url(&url)?;
	}

	Ok(())
}

#[tokio::test]
async fn cached_literal_routes_are_checked_during_request_preparation() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let logical = OwnedServerName::try_from("logical.example").expect("test server name parses");

	for socket in ["0.0.0.0:8448", "[::]:8448", "[::ffff:127.0.0.1]:8448"] {
		let cached = CachedDest {
			dest: FedDest::Literal(socket.parse().expect("test socket parses")),
			host: logical.as_str().into(),
			expire: CachedDest::default_expire(),
			since: SystemTime::now(),
			srv: false,
		};

		fixture
			.services
			.resolver
			.cache
			.set_destination(&logical, &cached);

		let actual = fixture
			.services
			.resolver
			.get_actual_dest(&logical)
			.await?;

		let error = fixture
			.services
			.federation
			.prepare(&actual, &logical, VersionRequest {})
			.expect_err("cached denied literal is rejected before send");

		assert!(
			error
				.to_string()
				.contains("Not allowed to send requests to this IP")
		);
	}

	let socket = "[2001:4860:4860::8888]:9448"
		.parse()
		.expect("test socket parses");

	let cached = CachedDest {
		dest: FedDest::Literal(socket),
		host: logical.as_str().into(),
		expire: CachedDest::default_expire(),
		since: SystemTime::now(),
		srv: false,
	};

	fixture
		.services
		.resolver
		.cache
		.set_destination(&logical, &cached);

	let actual = fixture
		.services
		.resolver
		.get_actual_dest(&logical)
		.await?;

	let event_id =
		OwnedEventId::try_from("$event:logical.example").expect("test event ID parses");

	let request = fixture
		.services
		.federation
		.prepare(&actual, &logical, EventRequest { event_id })?;

	assert_eq!(request.url().host_str(), Some("[2001:4860:4860::8888]"));
	assert_eq!(request.url().port(), Some(9448));
	let authorization = request_authorization(&request);

	assert!(authorization.contains(logical.as_str()), "{authorization}");

	Ok(())
}

fn request_authorization(request: &Request) -> &str {
	request_header(request, &http::header::AUTHORIZATION)
}

fn request_header<'a>(request: &'a Request, name: &http::HeaderName) -> &'a str {
	request
		.headers()
		.get(name)
		.and_then(|value| value.to_str().ok())
		.unwrap_or_else(|| panic!("federation request has no {name} header"))
}

#[tokio::test]
async fn configured_ipv6_mapped_range_remains_load_bearing() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", ["::ffff:0:0/96"]));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let mapped = Url::parse("https://[::ffff:8.8.8.8]:8448/").expect("test URL parses");
	let native = Url::parse("https://[2001:4860:4860::8888]:8448/").expect("test URL parses");
	let ipv4 = Url::parse("https://8.8.8.8:8448/").expect("test URL parses");

	assert!(
		fixture
			.services
			.federation
			.validate_url(&mapped)
			.is_err()
	);

	fixture
		.services
		.federation
		.validate_url(&native)?;

	fixture.services.federation.validate_url(&ipv4)?;

	Ok(())
}

#[tokio::test]
async fn configured_ipv4_range_checks_mapped_addresses_only() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", ["127.0.0.0/8"]));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let mapped = Url::parse("https://[::ffff:127.0.0.1]:8448/").expect("test URL parses");
	let native = Url::parse("https://[::1]:8448/").expect("test URL parses");

	assert!(
		fixture
			.services
			.federation
			.validate_url(&mapped)
			.is_err()
	);

	fixture
		.services
		.federation
		.validate_url(&native)?;

	Ok(())
}

#[tokio::test]
async fn direct_and_delegated_routes_prepare_exact_authorities() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let event_id =
		OwnedEventId::try_from("$event:logical.example").expect("test event ID parses");

	let direct =
		OwnedServerName::try_from("[2001:4860:4860::8888]").expect("test server name parses");

	let actual = fixture
		.services
		.resolver
		.get_actual_dest(&direct)
		.await?;

	let request = fixture
		.services
		.federation
		.prepare(&actual, &direct, EventRequest { event_id: event_id.clone() })?;

	assert_eq!(request.url().host_str(), Some("[2001:4860:4860::8888]"));
	assert_eq!(request.url().port(), Some(8448));
	assert_eq!(request_host(&request), "[2001:4860:4860::8888]");
	let authorization = request_authorization(&request);

	assert!(authorization.contains("destination=\"[2001:4860:4860::8888]\""));
	for (name, host, port, signed_destination) in [
		("8.8.8.8", "8.8.8.8", 8448, "destination=8.8.8.8"),
		("8.8.8.8:443", "8.8.8.8", 443, "destination=\"8.8.8.8:443\""),
		("8.8.8.8:9448", "8.8.8.8", 9448, "destination=\"8.8.8.8:9448\""),
		("[::ffff:8.8.8.8]", "[::ffff:808:808]", 8448, "destination=\"[::ffff:8.8.8.8]\""),
		(
			"[::ffff:8.8.8.8]:9448",
			"[::ffff:808:808]",
			9448,
			"destination=\"[::ffff:8.8.8.8]:9448\"",
		),
		(
			"[2001:4860:4860::8888]:9448",
			"[2001:4860:4860::8888]",
			9448,
			"destination=\"[2001:4860:4860::8888]:9448\"",
		),
	] {
		let direct = OwnedServerName::try_from(name).expect("test server name parses");
		let actual = fixture
			.services
			.resolver
			.get_actual_dest(&direct)
			.await?;

		let request = fixture
			.services
			.federation
			.prepare(&actual, &direct, EventRequest { event_id: event_id.clone() })?;

		assert_eq!(request.url().host_str(), Some(host));
		assert_eq!(request.url().port_or_known_default(), Some(port));
		assert_eq!(request_host(&request), name);
		let authorization = request_authorization(&request);

		assert!(authorization.contains(signed_destination));
	}

	let logical = OwnedServerName::try_from("logical.example").expect("test server name parses");

	let denied = fixture
		.services
		.resolver
		.test_delegated_dest("[::1]")
		.await?;

	let error = fixture
		.services
		.federation
		.prepare(&denied, &logical, EventRequest { event_id: event_id.clone() })
		.expect_err("delegated denied literal is rejected before send");

	assert!(
		error
			.to_string()
			.contains("Not allowed to send requests to this IP")
	);

	let delegated = fixture
		.services
		.resolver
		.test_delegated_dest("[2001:4860:4860:0:0:0:0:8888]:9448")
		.await?;

	let request = fixture
		.services
		.federation
		.prepare(&delegated, &logical, EventRequest { event_id })?;

	assert_eq!(request.url().host_str(), Some("[2001:4860:4860::8888]"));
	assert_eq!(request.url().port(), Some(9448));
	assert_eq!(request_host(&request), "[2001:4860:4860:0:0:0:0:8888]:9448");
	let authorization = request_authorization(&request);

	assert!(authorization.contains("destination=logical.example"));

	Ok(())
}

fn request_host(request: &Request) -> &str { request_header(request, &http::header::HOST) }

#[tokio::test]
async fn empty_denylist_allows_final_private_literal_preparation() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let logical = OwnedServerName::try_from("logical.example").expect("test server name parses");
	let direct = OwnedServerName::try_from("[::1]").expect("test server name parses");
	let event_id =
		OwnedEventId::try_from("$event:logical.example").expect("test event ID parses");

	let actual = fixture
		.services
		.resolver
		.get_actual_dest(&direct)
		.await?;

	let request = fixture
		.services
		.federation
		.prepare(&actual, &logical, EventRequest { event_id })?;

	assert_eq!(request.url().host_str(), Some("[::1]"));
	assert_eq!(request.url().port(), Some(8448));

	Ok(())
}

#[tokio::test]
async fn disabled_federation_records_no_peer_status() -> Result {
	let config = Figment::new().merge(("federation.enable", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	assert_refused_without_a_record(&fixture, "remote.example".try_into()?, forbidden).await;

	Ok(())
}

async fn assert_refused_without_a_record(
	fixture: &Fixture,
	dest: &ServerName,
	refusal: fn(&Error) -> bool,
) {
	let federation = &fixture.services.federation;
	let client = &fixture.services.client.federation;
	let refused = async |entry: &str, result: Result<_>| {
		let error = result.expect_err(entry);

		assert!(refusal(&error), "{entry}: {error}");
		assert!(!federation.peer_has_failures(dest).await, "{entry}");
	};

	let result = federation.execute(dest, VersionRequest {}).await;

	refused("execute", result).await;

	let result = federation
		.execute_on_allow_self(client, dest, VersionRequest {})
		.await;

	refused("execute_on_allow_self", result).await;
}

fn forbidden(error: &Error) -> bool { error.status_code().eq(&StatusCode::FORBIDDEN) }

#[tokio::test]
async fn forbidden_server_records_no_peer_status() -> Result {
	let config = Figment::new()
		.merge(("federation.forbidden_remote_server_names", [r"^forbidden\.example$"]));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	assert_refused_without_a_record(&fixture, "forbidden.example".try_into()?, forbidden).await;

	Ok(())
}

#[tokio::test]
async fn denied_literal_records_no_peer_status() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let denied: OwnedServerName = "10.0.0.1:8448".try_into()?;

	assert_refused_without_a_record(&fixture, &denied, denied_address).await;
	assert!(federation.denies_route(&denied).await);

	Ok(())
}

fn denied_address(error: &Error) -> bool {
	error
		.to_string()
		.contains("Not allowed to send requests to this IP")
}

#[tokio::test]
async fn denied_cached_route_records_no_peer_status() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let logical: OwnedServerName = "logical.example".try_into()?;
	let route = |socket: &str| CachedDest {
		dest: FedDest::Literal(socket.parse().expect("test socket parses")),
		host: logical.as_str().into(),
		expire: CachedDest::default_expire(),
		since: SystemTime::now(),
		srv: false,
	};

	assert!(!federation.denies_route(&logical).await, "nothing is cached yet");

	let cache = &fixture.services.resolver.cache;

	cache.set_destination(&logical, &route("10.0.0.1:8448"));
	assert_refused_without_a_record(&fixture, &logical, denied_address).await;
	assert!(federation.denies_route(&logical).await);

	cache.set_destination(&logical, &route("8.8.8.8:8448"));
	assert!(!federation.denies_route(&logical).await);

	let shorthand = CachedDest {
		dest: FedDest::Named("127.1".into(), FedDest::default_port()),
		..route("8.8.8.8:8448")
	};

	cache.set_destination(&logical, &shorthand);
	assert_refused_without_a_record(&fixture, &logical, denied_address).await;
	assert!(federation.denies_route(&logical).await, "a numeric host is an address");

	Ok(())
}

#[tokio::test]
async fn self_destination_records_no_peer_status() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let own = fixture.services.globals.server_name();
	let refusal = "Won't send federation request to ourselves";
	let refused = federation
		.execute(own, VersionRequest {})
		.await
		.expect_err("federation loopback is off");

	assert!(refused.to_string().contains(refusal), "{refused}");
	assert!(!federation.peer_has_failures(own).await);

	Ok(())
}

#[tokio::test]
async fn shutdown_records_no_peer_status() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let stopping = &fixture.services.server.stopping;
	let interrupted = Error::from(IoError::from(Interrupted));
	let failed = err!("transport failed");
	let remote: OwnedServerName = "remote.example".try_into()?;

	federation.record_error(&remote, &interrupted);
	assert!(!federation.peer_has_failures(&remote).await, "an interrupted request");

	stopping.store(true, Ordering::Relaxed);
	federation.record_error(&remote, &failed);

	let resolved = federation
		.execute(&remote, VersionRequest {})
		.await;

	stopping.store(false, Ordering::Relaxed);

	let error = resolved.expect_err("resolution stops at shutdown");

	assert!(error.is_interrupted(), "{error}");
	assert!(!federation.peer_has_failures(&remote).await, "a failure while stopping");

	federation.record_error(&remote, &failed);
	assert!(federation.peer_has_failures(&remote).await, "a failure while running");

	Ok(())
}

#[tokio::test]
async fn failed_request_records_peer_status() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let client = &fixture.services.client.federation;
	let standard: OwnedServerName = "127.0.0.1:1".try_into()?;
	let allow_self: OwnedServerName = "127.0.0.1:2".try_into()?;

	federation
		.execute(&standard, VersionRequest {})
		.await
		.expect_err("nothing listens on port 1");

	federation
		.execute_on_allow_self(client, &allow_self, VersionRequest {})
		.await
		.expect_err("nothing listens on port 2");

	assert!(federation.peer_has_failures(&standard).await);
	assert!(federation.peer_has_failures(&allow_self).await);

	Ok(())
}

/// A request that runs out of time forgets the route and records a failure.
///
/// Its server accepts the connection and never answers. A server that moved is
/// then found by the next request.
#[tokio::test]
async fn a_bounded_request_gives_up_and_forgets_the_route() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let silent: OwnedServerName = listener.local_addr()?.to_string().try_into()?;
	let resolver = &fixture.services.resolver;

	resolver.get_actual_dest(&silent).await?;
	assert!(resolver.cache.has_destination(&silent).await, "the route is cached");

	assert_gives_up(&fixture, &silent).await;
	assert!(!resolver.cache.has_destination(&silent).await, "the route outlived the request");

	Ok(())
}

/// A route that lapses while its request waits is forgotten all the same.
///
/// A lapsed route can be kept through an outage of its server's site, so one
/// that did not answer must not stay stored.
#[tokio::test]
async fn a_bounded_request_forgets_a_route_that_lapsed_meanwhile() -> Result {
	let config = Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let silent: OwnedServerName = "silent.example".try_into()?;
	let cache = &fixture.services.resolver.cache;

	// Built on first use, which alone outlasts the route.
	LazyLock::force(&fixture.services.client.clients);

	let route = CachedDest {
		dest: FedDest::Literal(listener.local_addr()?),
		host: silent.as_str().into(),
		expire: timepoint_from_now(Duration::from_millis(150))?,
		since: SystemTime::now(),
		srv: false,
	};

	cache.set_destination(&silent, &route);
	assert_gives_up(&fixture, &silent).await;
	assert!(cache.stored_destination(&silent).await.is_err(), "the lapsed route is stored");

	Ok(())
}

async fn assert_gives_up(fixture: &Fixture, dest: &ServerName) {
	const LIMIT: Duration = Duration::from_millis(200);
	const PATIENCE: Duration = Duration::from_secs(5);

	let federation = &fixture.services.federation;
	let request = federation.execute_within(dest, VersionRequest {}, LIMIT);
	let error = timeout(PATIENCE, request)
		.await
		.expect("the request ends near its limit")
		.expect_err("nothing answers");

	let message = error.to_string();

	assert!(message.contains("did not answer within 200ms"), "{message}");
	assert!(federation.peer_has_failures(dest).await, "no failure was recorded");
}

/// The limit covers finding the server, not only asking it.
///
/// The name server never answers, so the request never gets as far as sending.
#[tokio::test]
async fn the_bound_covers_discovery() -> Result {
	let nameserver = UdpSocket::bind(("127.0.0.1", 0))?;
	let address = nameserver.local_addr()?.to_string();
	let config = Figment::new().merge(("network.dns.servers", [address]));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	assert_gives_up(&fixture, "remote.example".try_into()?).await;

	Ok(())
}

#[tokio::test]
async fn configured_proxy_keeps_literal_destination_policy() -> Result {
	let proxy = serde_json::json!({
		"global": { "url": "socks5h://proxy.internal:1080" },
	});

	let config = Figment::new().merge(("proxy", proxy));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let denied = OwnedServerName::try_from("[::1]").expect("test server name parses");
	let error = fixture
		.services
		.resolver
		.get_actual_dest(&denied)
		.await
		.expect_err("proxied denied literal is rejected before preparation");

	assert!(
		error
			.to_string()
			.contains("Not allowed to send requests to this IP")
	);

	let allowed =
		OwnedServerName::try_from("[2001:4860:4860::8888]").expect("test server name parses");

	let event_id =
		OwnedEventId::try_from("$event:logical.example").expect("test event ID parses");

	let actual = fixture
		.services
		.resolver
		.get_actual_dest(&allowed)
		.await?;

	let request = fixture
		.services
		.federation
		.prepare(&actual, &allowed, EventRequest { event_id })?;

	assert_eq!(request.url().host_str(), Some("[2001:4860:4860::8888]"));
	assert_eq!(request.url().port(), Some(8448));

	Ok(())
}

fn federation_error(status: StatusCode) -> Error {
	let server = OwnedServerName::try_from("remote.example").expect("valid server name");
	let body = ErrorBody::Json(Value::Null);

	Error::Federation(server, body.into_error(status))
}

fn federation_error_notjson(status: StatusCode) -> Error {
	let server = OwnedServerName::try_from("remote.example").expect("valid server name");
	let deserialization_error =
		serde_json::from_slice::<Value>(b"<html>bad gateway</html>").expect_err("not valid json");

	let body = ErrorBody::NotJson {
		bytes: Bytes::from_static(b"<html>bad gateway</html>"),
		deserialization_error: Arc::new(deserialization_error),
	};

	Error::Federation(server, body.into_error(status))
}

#[test]
fn content_4xx_is_not_a_peer_failure() {
	for status in [
		StatusCode::BAD_REQUEST,
		StatusCode::UNAUTHORIZED,
		StatusCode::FORBIDDEN,
		StatusCode::NOT_FOUND,
	] {
		assert!(classify_error(&federation_error(status)).is_none(), "{status} recorded");
	}
}

#[test]
fn content_4xx_notjson_is_transient() {
	// A non-JSON 4xx body means a proxy or CDN answered, not the homeserver,
	// so it records a transient failure, unlike a content-level 4xx with JSON.
	for status in [
		StatusCode::BAD_REQUEST,
		StatusCode::UNAUTHORIZED,
		StatusCode::FORBIDDEN,
		StatusCode::NOT_FOUND,
	] {
		let verdict = classify_error(&federation_error_notjson(status));

		assert!(matches!(verdict, Some(Classification::Transient)), "{status} not transient");
	}
}

/// What a peer says about its own media is an answer, though its status is 5xx.
///
/// The same status without such a code still counts against the peer, and no
/// code excuses a rate limit or a peer that is gone.
#[test]
fn a_media_answer_is_not_a_peer_failure() {
	for (status, errcode) in [
		(StatusCode::GATEWAY_TIMEOUT, "M_NOT_YET_UPLOADED"),
		(StatusCode::BAD_GATEWAY, "M_TOO_LARGE"),
	] {
		let answer = classify_error(&federation_errcode(status, errcode));
		let failure = classify_error(&federation_errcode(status, "M_UNKNOWN"));

		assert!(answer.is_none(), "{errcode}");
		assert!(matches!(failure, Some(Classification::Transient)), "{status}");
	}

	let limited = federation_errcode(StatusCode::TOO_MANY_REQUESTS, "M_TOO_LARGE");
	let gone = federation_errcode(StatusCode::GONE, "M_TOO_LARGE");

	assert!(matches!(classify_error(&limited), Some(Classification::Transient)));
	assert!(matches!(classify_error(&gone), Some(Classification::Permanent)));
	assert!(classify_error(&err!(ResponseTooLarge("too large"))).is_none());
}

fn federation_errcode(status: StatusCode, errcode: &str) -> Error {
	let server = OwnedServerName::try_from("remote.example").expect("valid server name");
	let body = format!(r#"{{"errcode": "{errcode}", "error": "About the media."}}"#);
	let response = Response::builder()
		.status(status)
		.body(body.as_bytes())
		.expect("test response builds");

	Error::Federation(server, RumaError::from_http_response(response))
}

#[test]
fn gone_is_permanent() {
	let verdict = classify_error(&federation_error(StatusCode::GONE));

	assert!(matches!(verdict, Some(Classification::Permanent)));
}

#[test]
fn server_error_and_rate_limit_are_transient() {
	for status in [
		StatusCode::TOO_MANY_REQUESTS,
		StatusCode::INTERNAL_SERVER_ERROR,
		StatusCode::SERVICE_UNAVAILABLE,
	] {
		assert!(
			matches!(classify_error(&federation_error(status)), Some(Classification::Transient)),
			"{status} not transient"
		);
	}
}

#[test]
fn non_federation_error_is_transient() {
	let error = err!(BadServerResponse("transport failure"));

	assert!(matches!(classify_error(&error), Some(Classification::Transient)));
}

#[test]
fn content_rejection_is_only_the_unrecorded_class() {
	assert!(is_content_rejection(&federation_error(StatusCode::FORBIDDEN)));
	assert!(is_content_rejection(&federation_error(StatusCode::PAYLOAD_TOO_LARGE)));
	assert!(!is_content_rejection(&federation_error(StatusCode::GONE)));
	assert!(!is_content_rejection(&federation_error(StatusCode::BAD_GATEWAY)));
	assert!(!is_content_rejection(&federation_error(StatusCode::TOO_MANY_REQUESTS)));
	assert!(!is_content_rejection(&federation_error_notjson(StatusCode::NOT_FOUND)));
	assert!(!is_content_rejection(&err!(Request(Forbidden("local")))));
}

#[test]
fn legacy_row_has_no_timestamp() {
	let row = [u8::from(Classification::Permanent)];

	assert!(matches!(classify(&row), Classification::Permanent));
	assert_eq!(failure_secs(&row), None);
}

#[test]
fn timestamped_row_round_trips() {
	let secs: u64 = 1_700_000_000;
	let mut row = [0_u8; 9];
	row[0] = u8::from(Classification::Transient);
	row[1..].copy_from_slice(&secs.to_be_bytes());

	assert!(matches!(classify(&row), Classification::Transient));
	assert_eq!(failure_secs(&row), Some(secs));
}

fn transient_verdict(anchor_secs: u64, streak: u32, now: u64) -> ShouldAttempt {
	attempt_verdict(&Backoff {
		class: Classification::Transient,
		anchor_secs,
		streak,
		now,
		window_secs: 180,
		grace_secs: 15,
		retry_until: None,
	})
}

fn no_before(secs: u64) -> ShouldAttempt {
	ShouldAttempt::No {
		earliest_retry: UNIX_EPOCH + Duration::from_secs(secs),
	}
}

#[test]
fn grace_tier_holds_then_releases() {
	// A lone transient failure retries once `grace` (15s) elapses.
	assert_eq!(transient_verdict(1000, 1, 1010), no_before(1015));
	assert!(matches!(transient_verdict(1000, 1, 1015), ShouldAttempt::Yes));
	assert!(matches!(transient_verdict(1000, 1, 2000), ShouldAttempt::Yes));
}

#[test]
fn quadratic_curve_climbs_with_streak() {
	// window * streak^2 past the anchor: streak 2 -> 720s, streak 3 -> 1620s.
	assert_eq!(transient_verdict(1000, 2, 1500), no_before(1720));
	assert_eq!(transient_verdict(1000, 3, 1500), no_before(2620));
}

#[test]
fn verdict_is_monotonic_and_honors_the_deadline() {
	// streak 2 anchors earliest_retry at 1000 + 720: No until exactly then,
	// then Yes and staying, never releasing early at a window boundary.
	for now in [1000, 1500, 1719] {
		assert_eq!(transient_verdict(1000, 2, now), no_before(1720), "released early at {now}");
	}

	for now in [1720, 1721, 100_000] {
		assert!(
			matches!(transient_verdict(1000, 2, now), ShouldAttempt::Yes),
			"not released at {now}"
		);
	}
}

#[test]
fn permanent_ignores_streak_and_caps_at_max() {
	let max = MAX_BACKOFF.as_secs();
	let permanent = |now| {
		attempt_verdict(&Backoff {
			class: Classification::Permanent,
			anchor_secs: 1000,
			streak: 1,
			now,
			window_secs: 180,
			grace_secs: 15,
			retry_until: None,
		})
	};

	assert_eq!(permanent(1000 + max - 1), no_before(1000 + max));
	assert!(matches!(permanent(1000 + max), ShouldAttempt::Yes));
}

#[test]
fn curve_saturates_at_max_backoff() {
	// A large streak saturates window * streak^2 at MAX_BACKOFF, no overflow.
	assert_eq!(transient_verdict(1000, u32::MAX, 1000), no_before(1000 + MAX_BACKOFF.as_secs()));
}

#[test]
fn disabled_grace_uses_the_curve_from_the_first_failure() {
	let verdict = attempt_verdict(&Backoff {
		class: Classification::Transient,
		anchor_secs: 1000,
		streak: 1,
		now: 1000,
		window_secs: 180,
		grace_secs: 0,
		retry_until: None,
	});

	// streak 1 with grace disabled uses window * 1 = 180s, not the grace tier.
	assert_eq!(verdict, no_before(1180));
}

#[test]
fn delay_secs_selects_the_tier() {
	let delay = |class, streak, grace_secs| {
		Backoff {
			class,
			anchor_secs: 0,
			streak,
			now: 0,
			window_secs: 180,
			grace_secs,
			retry_until: None,
		}
		.delay_secs()
	};

	assert_eq!(delay(Classification::Permanent, 1, 15), MAX_BACKOFF.as_secs());
	assert_eq!(delay(Classification::Transient, 1, 15), 15);
	assert_eq!(delay(Classification::Transient, 3, 15), 1_620);
	assert_eq!(delay(Classification::Transient, u32::MAX, 15), MAX_BACKOFF.as_secs());
}

#[test]
fn fold_streak_tracks_anchor_and_oldest() {
	let window_secs = 180;
	let grace_secs = 15;

	// A legacy one-byte row carries no instant; the anchor falls back to the
	// bucket start.
	let legacy = [u8::from(Classification::Transient)];
	let first = fold_streak(window_secs, grace_secs, None, 10, &legacy);

	assert_eq!(first.anchor_secs, 10 * window_secs);
	assert_eq!(first.oldest_bucket, 10);
	assert_eq!(first.latest_bucket, 10);
	assert!(matches!(first.class, Classification::Transient));

	// A nine-byte row soon after overrides the class and anchor, but the oldest
	// bucket sticks.
	let secs: u64 = 12 * window_secs + 5;
	let mut newer = [0_u8; 9];
	newer[0] = u8::from(Classification::Permanent);
	newer[1..].copy_from_slice(&secs.to_be_bytes());

	let second = fold_streak(window_secs, grace_secs, Some(first), 12, &newer);

	assert_eq!(second.anchor_secs, secs);
	assert_eq!(second.oldest_bucket, 10);
	assert_eq!(second.latest_bucket, 12);
	assert!(matches!(second.class, Classification::Permanent));
}

#[test]
fn a_retry_deadline_outlasts_a_shorter_curve() {
	let backoff = |retry_until| Backoff {
		class: Classification::Transient,
		anchor_secs: 1000,
		streak: 1,
		now: 1500,
		window_secs: 180,
		grace_secs: 15,
		retry_until,
	};

	// The grace alone releases at 1015; the peer asked for 2000.
	assert_eq!(attempt_verdict(&backoff(Some(2000))), no_before(2000));
	assert!(matches!(attempt_verdict(&backoff(Some(1005))), ShouldAttempt::Yes));
	assert_eq!(backoff(Some(1005)).earliest_secs(), 1015);
}

#[test]
fn a_retry_deadline_rides_a_row_of_its_own() {
	let secs: u64 = 1_700_000_000;
	let deadline = failure_row(Classification::Transient, secs, Some(secs + 600));
	let failure = failure_row(Classification::Permanent, secs + 5, None);

	// Readers of the nine-byte row take its first nine bytes and ignore the tail.
	assert_eq!(deadline.len(), 17);
	assert!(matches!(classify(&deadline), Classification::Transient));
	assert_eq!(failure_secs(&deadline), Some(secs));
	assert_eq!(retry_until_secs(&deadline), Some(secs + 600));
	assert_eq!(failure.len(), 9);
	assert_eq!(retry_until_secs(&failure), None);

	// Keyed past its deadline, a deadline row adds its deadline and nothing else.
	let failed = fold_streak(180, 15, None, 10, &failure);
	let bounded = fold_streak(180, 15, Some(failed), 20, &deadline);

	assert_eq!(bounded.retry_until, Some(secs + 600));
	assert_eq!((bounded.oldest_bucket, bounded.latest_bucket), (secs / 180, secs / 180));
	assert_eq!(bounded.anchor_secs, secs + 5);
	assert!(matches!(bounded.class, Classification::Permanent));

	// Folded first, it neither starts the failure streak nor anchors it.
	let alone = fold_streak(180, 15, None, 5, &deadline);
	let after = fold_streak(180, 15, Some(alone), 10, &failure);

	assert_eq!((alone.oldest_bucket, alone.anchor_secs), (secs / 180, secs));
	assert_eq!((after.oldest_bucket, after.latest_bucket), (secs / 180, secs / 180));
	assert_eq!(after.retry_until, Some(secs + 600));
}

#[tokio::test]
async fn a_named_retry_deadline_holds_back_the_peer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let limited: OwnedServerName = "limited.example".try_into()?;
	let greedy: OwnedServerName = "greedy.example".try_into()?;
	let max = MAX_BACKOFF.as_secs();
	let now = now_secs();

	federation.record_retry_after(&limited, now + 3_600);
	federation.record_retry_after(&greedy, u64::MAX);

	let earliest = async |server: &ServerName| {
		let backoff = federation
			.peer_backoff(server)
			.await
			.expect("a failure row is recorded");

		backoff.anchor_secs + backoff.delay_secs
	};

	assert!(matches!(federation.should_attempt(&limited).await, ShouldAttempt::No { .. }));
	assert_eq!(earliest(&limited).await, now + 3_600);

	// A later failure in the current bucket leaves the deadline standing.
	federation.record_failure(&limited, Classification::Transient);

	let failures = federation
		.peer_snapshot()
		.ready_filter(|&(server, ..)| server == limited)
		.count()
		.await;

	assert_eq!(earliest(&limited).await, now + 3_600);
	assert_eq!(failures, 1, "the deadline is not listed as a failure");

	let clamped = earliest(&greedy).await;

	assert!((now + max..=now_secs() + max).contains(&clamped), "{clamped}");

	Ok(())
}

#[tokio::test]
async fn reachability_leaves_a_running_retry_deadline() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let limited: OwnedServerName = "limited.example".try_into()?;
	let lapsed: OwnedServerName = "lapsed.example".try_into()?;
	let held = async |server: &ServerName| {
		matches!(federation.should_attempt(server).await, ShouldAttempt::No { .. })
	};

	federation.record_retry_after(&limited, now_secs() + 3_600);
	federation.record_failure(&limited, Classification::Transient);

	assert!(federation.note_peer_alive(&limited).await, "inbound activity kept the failure");
	assert!(held(&limited).await, "inbound activity cleared the running deadline");
	assert!(!federation.note_peer_alive(&limited).await, "a failure row survived");

	federation.record_success(&limited).await;

	assert!(held(&limited).await, "an outbound success cleared the running deadline");

	// The deadline is clamped to now, so it has passed when the success lands.
	federation.record_retry_after(&lapsed, 0);
	federation.record_success(&lapsed).await;

	assert!(!federation.peer_has_failures(&lapsed).await, "a passed deadline survived");
	assert!(federation.reset_peer(&limited).await, "an operator reset found no row");
	assert!(!held(&limited).await, "an operator reset kept the running deadline");

	Ok(())
}

#[tokio::test]
async fn the_allow_self_entry_point_can_ask_this_server() -> Result {
	let config = Figment::new()
		.merge(("server_name", "127.0.0.1:2"))
		.merge(("network.http.ip_range_denylist", Vec::<String>::new()));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let own = fixture.services.globals.server_name();
	let refusal = "Won't send federation request to ourselves";

	let refused = federation
		.execute(own, VersionRequest {})
		.await
		.expect_err("federation loopback is off");

	let attempted = federation
		.execute_allow_self(own, VersionRequest {})
		.await
		.expect_err("nothing listens on port 2");

	assert!(refused.to_string().contains(refusal), "{refused}");
	assert!(!attempted.to_string().contains(refusal), "{attempted}");

	Ok(())
}
