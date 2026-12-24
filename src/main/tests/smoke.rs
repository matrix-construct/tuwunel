#![cfg(test)]

use std::{future::Ready, net::TcpListener, panic::catch_unwind};

use insta::{assert_debug_snapshot, with_settings};
use reqwest::StatusCode;
use serde_json::Value;
use tuwunel::{Args, Runtime, Server};
use tuwunel_core::{
	Result,
	http::{HeaderValue, Request as HttpRequest, header::AUTHORIZATION},
	ruma::api::federation::authentication::{XMatrix, XMatrixSigningInput},
};
use tuwunel_service::Services;

use self::fixture::boot;

#[expect(dead_code)] // Only the readiness probe is used from the client harness.
mod client;
mod fixture;

// Parallel boots share one tracing registry, which holds at most 4096 threads.
const POOL_CAP: &str = "database.pool.max_workers=64";

#[test]
fn dummy() {}

#[test]
#[should_panic = "dummy"]
fn panic_dummy() { panic!("dummy") }

#[test]
fn smoke() -> Result {
	with_settings!({
		description => "Smoke Test",
		snapshot_suffix => "smoke_test",
	}, {
		let listener = TcpListener::bind(("127.0.0.1", 0))?;
		let port = listener.local_addr()?.port();

		let args = Args::default_test(&["smoke", "fresh", "cleanup"])
			.with_option(format!("http.listen.port={port}"));

		let runtime = Runtime::new(Some(&args))?;
		let server = Server::new(Some(&args), Some(&runtime))?;

		// the reservation ends here so the server can take the port
		drop(listener);

		let result = tuwunel::exec(&server, runtime);

		assert_debug_snapshot!(result);
		result
	})
}

#[test]
fn boot_removes_database_on_unwind() -> Result {
	let name = "boot-unwind";
	let path = Args::test_database_path(name);
	let options = ["logging.enable=false", POOL_CAP];
	let panic = catch_unwind(|| -> Result {
		boot(name, options, |_: &Services, _: &str| -> Ready<Result> {
			assert!(path.is_dir());
			panic!("unwind the boot exercise");
		})
	})
	.expect_err("boot exercise did not panic");

	assert_eq!(panic.downcast_ref::<&str>(), Some(&"unwind the boot exercise"));
	assert!(!path.try_exists()?);

	Ok(())
}

/// An inbound federation request and a client request needing outbound
/// federation both answer 403 while federation is disabled.
///
/// The room summary request names a remote alias, so answering it needs a
/// federation query the server must refuse before any lookup or connection. The
/// directory route answers the same refusal as an unknown alias.
#[test]
fn boots_with_federation_disabled() -> Result {
	let options = ["federation.enable=false", "logging.enable=false", POOL_CAP];

	boot("federation-disabled", options, async |services, base| {
		let inbound = format!("{base}/_matrix/federation/v1/version");
		let outbound = format!("{base}/_matrix/client/v1/room_summary/%23room:remote.example");

		expect_federation_disabled(services, &inbound).await?;
		expect_federation_disabled(services, &outbound).await?;

		let directory = format!("{base}/_matrix/client/v3/directory/room/%23room:remote.example");

		expect_error(services, &directory, StatusCode::NOT_FOUND, "M_NOT_FOUND")
			.await
			.map(drop)
	})
}

async fn expect_federation_disabled(services: &Services, url: &str) -> Result {
	let body = expect_error(services, url, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;

	assert_eq!(body["error"], "M_FORBIDDEN: Federation is disabled.", "{url}");
	Ok(())
}

/// A failed appservice load leaves the server serving, and its stop clean.
///
/// Two configured appservices share a token, which the load refuses. `boot`
/// returns the error of any stage of the run or the stop.
#[test]
fn a_failed_service_leaves_the_stop_clean() -> Result {
	let options = [
		r#"appservice.first.as_token="smoke-shared-as-token""#,
		r#"appservice.first.hs_token="smoke-first-hs-token""#,
		r#"appservice.first.sender_localpart="smoke_first""#,
		r#"appservice.second.as_token="smoke-shared-as-token""#,
		r#"appservice.second.hs_token="smoke-second-hs-token""#,
		r#"appservice.second.sender_localpart="smoke_second""#,
		"logging.enable=false",
		POOL_CAP,
	];

	boot("failed-service", options, async |services, base| {
		services.appservice.loaded().await;
		assert!(!services.appservice.ready(), "the shared token was accepted");

		let versions = format!("{base}/_matrix/client/versions");
		let response = services
			.client
			.clients
			.default
			.get(&versions)
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::OK);
		Ok(())
	})
}

/// An alias server that refuses the connection, and one that accepts it and
/// never answers, each read as a gateway error rather than a server fault.
///
/// The room summary and the directory route answer alike. The held listener
/// completes the TCP handshake from its backlog and leaves the TLS hello
/// unanswered, so the connect timeout fires.
#[test]
fn unreachable_alias_server_answers_as_a_gateway() -> Result {
	let options = [
		"logging.enable=false",
		"network.http.ip_range_denylist=[]",
		"network.http.conn_timeout=1",
		POOL_CAP,
	];

	boot("alias-unreachable", options, async |services, base| {
		let listener = TcpListener::bind(("127.0.0.1", 0))?;
		let silent = listener.local_addr()?.to_string();

		expect_alias_failure(services, base, "127.0.0.1:1").await?;
		expect_alias_failure(services, base, &silent).await
	})
}

async fn expect_alias_failure(services: &Services, base: &str, server: &str) -> Result {
	let summary = format!("{base}/_matrix/client/v1/room_summary/%23room:{server}");
	let directory = format!("{base}/_matrix/client/v3/directory/room/%23room:{server}");

	for url in [&summary, &directory] {
		expect_error(services, url, StatusCode::BAD_GATEWAY, "M_CONNECTION_FAILED").await?;
	}

	Ok(())
}

async fn expect_error(
	services: &Services,
	url: &str,
	status: StatusCode,
	errcode: &str,
) -> Result<Value> {
	let response = services
		.client
		.clients
		.default
		.get(url)
		.send()
		.await?;

	assert_eq!(response.status(), status, "{url}");

	let body: Value = response.json().await?;

	assert_eq!(body["errcode"], errcode, "{url}");
	Ok(body)
}

/// A signature without content cannot authenticate a non-canonical body.
///
/// Signing the empty request models a replayed header from a body-less request.
/// The canonical JSON error proves refusal before typed request parsing.
#[test]
fn content_less_signature_cannot_carry_a_body() -> Result {
	let options = ["logging.enable=false", POOL_CAP];

	boot("canonical-body", options, async |services, base| {
		let server_name = services.globals.server_name().to_owned();
		let uri = format!("{base}/_matrix/federation/v1/send/canonical-body");
		let request = HttpRequest::builder()
			.method("PUT")
			.uri(&uri)
			.body("")?;

		let input = XMatrixSigningInput::new(
			server_name.clone(),
			server_name.clone(),
			services.server_keys.keypair(),
		);

		let signature =
			XMatrix::sign_http_request(&request, input).expect("sign the empty request");

		let body = format!(
			r#"{{"origin":"{server_name}","origin_server_ts":1,"pdus":[],"edus":[],"x":0.5}}"#
		);
		let response = services
			.client
			.clients
			.default
			.put(&uri)
			.header(AUTHORIZATION, HeaderValue::from(&signature))
			.body(body)
			.send()
			.await?;

		assert_eq!(response.status(), StatusCode::BAD_REQUEST);

		let body: Value = response.json().await?;

		assert_eq!(body["errcode"], "M_BAD_JSON");
		assert_eq!(body["error"], "M_BAD_JSON: Request body is not canonical JSON.");
		Ok(())
	})
}
