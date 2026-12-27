#![cfg(test)]
#![cfg(feature = "email")]

use std::net::TcpListener;

use futures::future::{join_all, try_join};
use reqwest::{RequestBuilder, StatusCode, header::RETRY_AFTER};
use serde_json::{Value, from_str, json};
use tokio::net::{TcpListener as TokioTcpListener, TcpStream};
use tuwunel_core::{
	Err, Result,
	ruma::{MilliSecondsSinceUnixEpoch, UserId, thirdparty::Medium},
};
use tuwunel_service::Services;

use self::{fixture::boot, smtp::capture_email};

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;
mod fixture;
mod smtp;

const SECRET: &str = "email-request-limit-secret";

/// The address the test binds to an account.
///
/// A password-change request names it, so it passes the not-found check and
/// reaches the limits.
const BOUND: &str = "bound@example.test";

/// The client-address burst.
///
/// The server fixes it at five requests at once, then one every five seconds,
/// so a probe sent within a second of its burst finds no token left.
const BURST: u8 = 5;

/// The seconds needed to replenish one token.
///
/// The probe may name fewer, since the bucket refills while its burst is sent.
const REFILL: u64 = 5;

const VALIDATE: &str = "_tuwunel/3pid/email/validate";
const LIMITED: &str = "M_LIMIT_EXCEEDED";
const PAGE_LIMITED: &str = "Too many requests";
const SEND_FAILED: &str = "Failed to send email";
const RELAY_FAILURE: &str = "Connection";
const NO_ADDRESS: &str = "Can't extract authentication rate-limit IP";

/// A route the client-address limit covers.
///
/// Every one spends the same allowance, so a burst spent through one route is
/// refused on all of them.
#[derive(Clone, Copy, Debug)]
enum Route {
	Registration,
	Management,
	PasswordChange,
	PageGet,
	PagePost,
}

/// Email verification requests take the client address password login uses.
///
/// With a header source configured, that header keys the limit, one the client
/// sets is ignored, and a request without it is refused. With none configured,
/// the fixture's loopback peer is not limited per client address.
#[test]
#[tracing::instrument(level = "debug")]
fn email_requests_take_the_rate_limit_address() -> Result {
	let common = [
		"logging.global_default=false",
		"smtp.connection_uri='smtp://127.0.0.1:1'",
		"smtp.sender='test@example.test'",
		"well_known.client='https://example.test'",
		"smtp.require_email_for_registration=true",
		"registration.enable=true",
	];

	let header = ["http.ip_source=\"x_real_ip\""];

	boot("email-request-limit-header", common.into_iter().chain(header), header_source)?;
	boot("email-request-limit-socket", common, socket_source)
}

/// A timed-out email request leaves the same attempt free to send again.
///
/// The relay accepts the first connection and says nothing. The repeat then
/// sends, so the request that timed out no longer holds the session either.
#[test]
#[tracing::instrument(level = "debug")]
fn a_stalled_send_is_retried() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let relay = format!("smtp.connection_uri='smtp://{}'", listener.local_addr()?);
	let options = [
		"logging.enable=false",
		relay.as_str(),
		"smtp.sender='test@example.test'",
		"well_known.client='https://example.test'",
		"http.request_timeout=2",
	];

	boot("email-stalled-send", options, async |services, base| {
		let attempt = || request(services, base, Route::Management, None, "stalled");
		let relay = silent_connection(&listener);
		let ((status, _), stream) = try_join(attempt(), relay).await?;

		if status != StatusCode::GATEWAY_TIMEOUT {
			return Err!("expected 504 from the stalled send, got {status}");
		}

		drop(stream);

		let ((status, text), message) = try_join(attempt(), capture_email(listener)).await?;

		if status != StatusCode::OK || !message.contains("request-stalled@example.test") {
			return Err!("expected 200 and a message on the retry, got {status}: {text}");
		}

		Ok(())
	})
}

/// Accepts one connection and keeps it open without a greeting.
///
/// The listener stays open for the next one.
#[tracing::instrument(level = "debug", skip_all)]
async fn silent_connection(listener: &TcpListener) -> Result<TcpStream> {
	let listener = listener.try_clone()?;

	listener.set_nonblocking(true)?;

	let (stream, _) = TokioTcpListener::from_std(listener)?
		.accept()
		.await?;

	Ok(stream)
}

/// Each route is refused from an address whose burst is spent.
///
/// Every request also carries a fresh `X-Forwarded-For`, so a limit keyed on
/// it would refuse none of them.
#[tracing::instrument(level = "debug", skip_all)]
async fn header_source(services: &Services, base: &str) -> Result {
	let owner = UserId::parse_with_server_name("owner", services.globals.server_name())?;
	let now = MilliSecondsSinceUnixEpoch::now();

	services.users.create(&owner, None, None).await?;
	services
		.threepid
		.put_binding(&owner, BOUND, Medium::Email, now, now)
		.await?;

	limited_after_burst(services, base, 1, Route::Registration).await?;
	limited_after_burst(services, base, 2, Route::Management).await?;
	limited_after_burst(services, base, 3, Route::PasswordChange).await?;
	limited_after_burst(services, base, 4, Route::PageGet).await?;
	limited_after_burst(services, base, 5, Route::PagePost).await?;
	failed_send_fails_again(services, base).await?;

	let (status, text) = request(services, base, Route::Management, None, "6").await?;

	if status != StatusCode::INTERNAL_SERVER_ERROR || !text.contains(NO_ADDRESS) {
		return Err!("without X-Real-IP: expected 500 {NO_ADDRESS:?}, got {status}: {text}");
	}

	Ok(())
}

/// With no source configured, the loopback peer is not limited.
///
/// It may stand for every client of a local proxy, so one more page load than
/// the burst allows still succeeds.
#[tracing::instrument(level = "debug", skip_all)]
async fn socket_source(services: &Services, base: &str) -> Result {
	let loads = 0..=BURST;
	let pages = loads.map(async |n| {
		let (status, text) = send(services.client.clients.default.get(page(base))).await?;

		if status != StatusCode::OK {
			return Err!("loopback page load {n}: expected 200, got {status}: {text}");
		}

		Ok(())
	});

	join_all(pages).await.into_iter().collect()
}

/// Spends the burst of one /64 on management requests, then probes from it.
///
/// Each request names its own address in the prefix through `X-Real-IP`, and
/// each probe has its own /64. A management request passes both limits and
/// fails at the mail relay, which the fixture leaves unreachable. The refusal
/// names the wait in `Retry-After`, and a Matrix error in its body too.
#[tracing::instrument(level = "debug", skip(services, base))]
async fn limited_after_burst(services: &Services, base: &str, probe: u8, route: Route) -> Result {
	let real_ip = |host: u8| format!("2001:db8:0:{probe}::{host}");
	let requests = 1..=BURST;
	let burst = requests.map(async |n| {
		let real_ip = real_ip(n);
		let tag = format!("{probe}{n}");
		let (status, text) =
			request(services, base, Route::Management, Some(&real_ip), &tag).await?;

		if !text.contains(SEND_FAILED) {
			return Err!("{real_ip} request {n}: expected {SEND_FAILED:?}, got {status}: {text}");
		}

		Ok(())
	});

	join_all(burst)
		.await
		.into_iter()
		.collect::<Result>()?;

	let tag = format!("{probe}0");
	let response = build(services, base, route, Some(&real_ip(0)), &tag)
		.send()
		.await?;

	let status = response.status();
	let retry_after = response
		.headers()
		.get(RETRY_AFTER)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.parse().ok())
		.unwrap_or_default();

	let text = response.text().await?;
	let expected = match route {
		| Route::PageGet | Route::PagePost => PAGE_LIMITED,
		| _ => LIMITED,
	};

	if status != StatusCode::TOO_MANY_REQUESTS || !text.contains(expected) {
		return Err!("{route:?} past the burst: expected 429 {expected:?}, got {status}: {text}");
	}

	if !(1..=REFILL).contains(&retry_after) {
		return Err!("{route:?} past the burst: Retry-After is {retry_after}: {text}");
	}

	if expected == LIMITED {
		let body: Value = from_str(&text)?;

		assert_eq!(body["retry_after_ms"], retry_after.saturating_mul(1000), "{route:?}");
	}

	Ok(())
}

/// Builds one request with a fresh `X-Forwarded-For`.
///
/// The `tag` makes that header unique, and the email address of a token request
/// too, except that a password-change request names the bound address.
fn build(
	services: &Services,
	base: &str,
	route: Route,
	real_ip: Option<&str>,
	tag: &str,
) -> RequestBuilder {
	let http = &services.client.clients.default;
	let email = format!("request-{tag}@example.test");
	let token = |path: &str, email: &str| {
		let body = json!({"email": email, "client_secret": SECRET, "send_attempt": 1});

		http.post(format!("{base}/_matrix/client/v3/{path}"))
			.json(&body)
	};

	let empty: [(&str, &str); 0] = [];
	let request = match route {
		| Route::Registration => token("register/email/requestToken", &email),
		| Route::Management => token("account/3pid/email/requestToken", &email),
		| Route::PasswordChange => token("account/password/email/requestToken", BOUND),
		| Route::PageGet => http.get(page(base)),
		| Route::PagePost => http.post(page(base)).form(&empty),
	};

	real_ip
		.into_iter()
		.fold(request, |request, real_ip| request.header("X-Real-IP", real_ip))
		.header("X-Forwarded-For", format!("198.51.100.{tag}"))
}

/// A message the relay never took is sent again when the same attempt repeats.
///
/// A success would leave the client waiting for a mail that never comes.
#[tracing::instrument(level = "debug", skip_all)]
async fn failed_send_fails_again(services: &Services, base: &str) -> Result {
	for repeat in 0..3 {
		let real_ip = Some("2001:db8:0:7::1");
		let (status, text) = request(services, base, Route::Management, real_ip, "7").await?;

		if status != StatusCode::BAD_REQUEST || !text.contains(SEND_FAILED) {
			return Err!("repeat {repeat}: expected 400 {SEND_FAILED:?}, got {status}: {text}");
		}

		if text.contains(RELAY_FAILURE) {
			return Err!("repeat {repeat}: the relay's own error reached the caller: {text}");
		}
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip(services, base))]
async fn request(
	services: &Services,
	base: &str,
	route: Route,
	real_ip: Option<&str>,
	tag: &str,
) -> Result<(StatusCode, String)> {
	send(build(services, base, route, real_ip, tag)).await
}

fn page(base: &str) -> String { format!("{base}/{VALIDATE}") }

#[tracing::instrument(level = "debug", skip_all)]
async fn send(request: RequestBuilder) -> Result<(StatusCode, String)> {
	let response = request.send().await?;
	let status = response.status();
	let text = response.text().await?;

	Ok((status, text))
}
