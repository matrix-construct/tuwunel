//! Every refusal for a rate limit names its wait.
//!
//! Each configurable limit allows one request a second in a burst of one, so a
//! repeated request is soon refused and one second is the wait it names.

#![cfg(test)]
#![cfg(feature = "oidc")]

use std::{iter::repeat_with, net::Ipv4Addr};

use reqwest::{
	RequestBuilder, StatusCode,
	header::{ACCESS_CONTROL_EXPOSE_HEADERS, HeaderName, ORIGIN, RETRY_AFTER},
};
use serde_json::{Value, json};
use tuwunel_core::{Config, Err, Result, err};
use tuwunel_service::Services;

use self::{client::register, config::amend, fixture::boot};

#[expect(
	dead_code,
	reason = "Only registration is used from the client harness."
)]
mod client;
#[path = "fixture/config.rs"]
mod config;
mod fixture;

const TOKEN: &str = "rate-limit-answers-test-token-0123456789";

const OPTIONS: [&str; 10] = [
	"logging.enable=false",
	"well_known.client=\"https://localhost\"",
	"authentication.oidc.native_auth=true",
	"authentication.oidc.rc_per_second=1",
	"authentication.oidc.rc_burst_count=1",
	"media.rc_create_per_second=1",
	"media.rc_create_burst_count=1",
	"media.max_pending_uploads=1",
	"rendezvous.rc_per_second=1",
	"rendezvous.rc_burst_count=1",
];

const ATTEMPTS: usize = 20;

struct Refusal {
	retry_after: u64,
	body: String,
}

#[test]
#[tracing::instrument(level = "debug")]
fn every_refusal_names_its_wait() -> Result { boot("rate-limit-answers", OPTIONS, exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "limited", TOKEN).await?;

	matrix_answers(services, base).await?;
	oauth_answers(services, base).await?;
	device_answers(services, base).await?;
	pending_uploads(services, base).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn matrix_answers(services: &Services, base: &str) -> Result {
	let http = &services.client.clients.default;
	let rendezvous = "_matrix/client/unstable/io.element.msc4388/rendezvous";
	let registration = json!({ "redirect_uris": ["https://localhost/callback"] });
	let register_client = http
		.post(format!("{base}/_tuwunel/oidc/registration"))
		.json(&registration);

	let create_session = http
		.post(format!("{base}/{rendezvous}"))
		.bearer_auth(TOKEN)
		.json(&json!({ "data": "payload" }));

	let requests = [
		("media ID", create_media(services, base)),
		("client registration", register_client),
		("QR session", create_session),
	];

	for (name, request) in requests {
		let Refusal { retry_after, body } = refusal(name, &request).await?;
		let body: Value = serde_json::from_str(&body)?;

		assert_eq!(retry_after, 1, "{name}");
		assert_eq!(body["errcode"], "M_LIMIT_EXCEEDED", "{name}");
		assert_eq!(body["retry_after_ms"], 1000, "{name}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn oauth_answers(services: &Services, base: &str) -> Result {
	let http = &services.client.clients.default;
	let post = |path: &str, form: &[(&str, &str)]| {
		http.post(format!("{base}/_tuwunel/oidc/{path}"))
			.form(form)
	};

	let authorize = http.get(format!("{base}/_tuwunel/oidc/authorize"));
	let approval = [("oidc_req_id", "none"), ("loginToken", "none")];
	let requests = [
		("token", post("token", &[("grant_type", "none")]), "slow_down"),
		("authorize", authorize, "Too many OIDC requests"),
		("approval page", post("_complete", &approval), "Too many OIDC requests"),
	];

	for (name, request, expected) in requests {
		names_one_second(name, &request, expected).await?;
	}

	Ok(())
}

/// The device limit is fixed at 60 requests in a burst.
///
/// The test spends it at the service for the address its requests come from,
/// again before each route, since a second gives one request back.
#[tracing::instrument(level = "debug", skip_all)]
async fn device_answers(services: &Services, base: &str) -> Result {
	let http = &services.client.clients.default;
	let url = |path: &str| format!("{base}/_tuwunel/oidc/{path}");
	let empty: [(&str, &str); 0] = [];
	let page = "Too many requests";
	let authorize_device = http
		.post(url("device_authorization"))
		.form(&empty);

	let requests = [
		("device authorization", authorize_device, "slow_down"),
		("device page", http.get(url("device")), page),
		("device consent page", http.get(url("device_callback")), page),
		("device consent", http.post(url("device_callback")).form(&empty), page),
	];

	let spend = || {
		services
			.oauth
			.check_device_rate_limit(Ipv4Addr::LOCALHOST.into())
	};

	for (name, request, expected) in requests {
		repeat_with(spend)
			.take_while(Result::is_ok)
			.for_each(drop);

		names_one_second(name, &request, expected).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip(request))]
async fn names_one_second(name: &str, request: &RequestBuilder, expected: &str) -> Result {
	let Refusal { retry_after, body } = refusal(name, request).await?;

	assert_eq!(retry_after, 1, "{name}");
	assert!(body.contains(expected), "{name}: {body}");

	Ok(())
}

/// The cap on unused media IDs names the time until the first of them expires.
///
/// With the create rate turned off, the unused ID made earlier fills the cap.
#[tracing::instrument(level = "debug", skip_all)]
async fn pending_uploads(services: &Services, base: &str) -> Result {
	let previous = amend(services, |mut config: Config| {
		config.media.rc_create_per_second = 0;
		config
	})?;

	let day = previous.media.create_unused_expiration_time;
	let request = create_media(services, base);
	let Refusal { retry_after, body } = refusal("pending uploads", &request).await?;
	let body: Value = serde_json::from_str(&body)?;

	let left = 1..=day;

	assert!(left.contains(&retry_after), "{retry_after} of {day}");
	assert_eq!(body["retry_after_ms"], retry_after.saturating_mul(1000));

	Ok(())
}

fn create_media(services: &Services, base: &str) -> RequestBuilder {
	services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/media/v1/create"))
		.bearer_auth(TOKEN)
}

/// Repeats a request until it is refused, as a client on another origin.
///
/// A page of another origin can read `Retry-After` only if the server exposes
/// it, so the refusal must do that as well as carry it.
#[tracing::instrument(level = "debug", skip(request))]
async fn refusal(name: &str, request: &RequestBuilder) -> Result<Refusal> {
	for _ in 0..ATTEMPTS {
		let response = request
			.try_clone()
			.ok_or_else(|| err!("{name}: the request cannot be repeated"))?
			.header(ORIGIN, "https://app.example.test")
			.send()
			.await?;

		if response.status() != StatusCode::TOO_MANY_REQUESTS {
			continue;
		}

		let header = |header: HeaderName| {
			response
				.headers()
				.get(header)
				.and_then(|value| value.to_str().ok())
				.unwrap_or_default()
		};

		let retry_after = header(RETRY_AFTER)
			.parse()
			.map_err(|_| err!("{name}: refused without a Retry-After in seconds"))?;

		let names_it = |name: &str| {
			name.trim()
				.eq_ignore_ascii_case(RETRY_AFTER.as_str())
		};

		let exposed = header(ACCESS_CONTROL_EXPOSE_HEADERS)
			.split(',')
			.any(names_it);

		assert!(exposed, "{name}: Retry-After is not exposed to other origins");

		let body = response.text().await?;

		return Ok(Refusal { retry_after, body });
	}

	Err!("{name}: not refused in {ATTEMPTS} attempts")
}
