#![cfg(test)]
#![cfg(feature = "email")]

use std::time::Duration;

use futures::StreamExt;
use reqwest::{Client, Response};
use serde_json::{Value, json};
use tokio::time::sleep;
use tuwunel_core::{
	Config, Result,
	ruma::{UserId, thirdparty::Medium},
};
use tuwunel_service::Services;

#[expect(dead_code)]
mod client;
#[path = "fixture/config.rs"]
mod config;
mod fixture;

use self::{client::register, config::amend, fixture::boot};

const ACCESS_TOKEN: &str = "email-domain-owner-access-token-at-least-32";
const SECRET: &str = "email-domain-test-secret";

/// How long an address waits between its validation and its use.
///
/// The two times are stored in milliseconds and must differ.
const PAUSE: Duration = Duration::from_millis(20);

/// The email domain policy applies before a token is sent or an address bound.
///
/// While registration is closed, unbound, bound and forbidden addresses get the
/// same refusal before any token is sent.
#[test]
fn email_domain_policy_applies_before_sending_and_binding() -> Result {
	let config = [
		"smtp.connection_uri='smtp://127.0.0.1:1'",
		"smtp.sender='test@example.test'",
		"well_known.client='https://example.test'",
		"smtp.require_email_for_registration=true",
		"smtp.forbidden_email_domains=['(^|[.])blocked[.]test$', '^strasse[.]test$']",
		"registration.enable=true",
	];

	boot("email-domain-denylist", config, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let http = Client::new();
	let owner = register(services, "email_owner", ACCESS_TOKEN).await?;

	for path in ["register/email/requestToken", "account/3pid/email/requestToken"] {
		for (email, expected_status, expected_code) in [
			("a+tag@BLOCKED.TEST", 403, "M_THREEPID_DENIED"),
			("b@sub.blocked.test", 403, "M_THREEPID_DENIED"),
			("c@straße.test", 403, "M_THREEPID_DENIED"),
			("a b@blocked.test", 400, "M_INVALID_PARAM"),
		] {
			let (status, response) = request_token(&http, base, path, email).await?;

			assert_eq!(status, expected_status, "{response}");
			assert_eq!(response["errcode"], expected_code);
		}
	}

	let sid = seed(services, "old@blocked.test").await?;
	let body = json!({
		"username": "denied_registration", "password": "registration-test-password",
		"auth": {"type": "m.login.email.identity",
			"threepid_creds": {"sid": sid, "client_secret": SECRET}},
	});

	let response = http
		.post(format!("{base}/_matrix/client/v3/register"))
		.json(&body)
		.send()
		.await?;

	let (status, response) = decode(response).await?;
	let denied =
		UserId::parse_with_server_name("denied_registration", services.globals.server_name())?;

	assert_eq!(status, 403, "{response}");
	assert_eq!(response["errcode"], "M_THREEPID_DENIED");
	assert!(!services.users.exists(&denied).await);

	adds_with_its_validation_time(services, &http, base, &owner).await?;

	let sid = seed(services, "add@blocked.test").await?;
	let body = json!({
		"sid": sid, "client_secret": SECRET,
		"auth": {"type": "m.login.password", "password": "tuwunel-test-harness-password",
			"identifier": {"type": "m.id.user", "user": owner}},
	});

	let response = http
		.post(format!("{base}/_matrix/client/v3/account/3pid/add"))
		.bearer_auth(ACCESS_TOKEN)
		.json(&body)
		.send()
		.await?;

	let (status, response) = decode(response).await?;

	assert_eq!(status, 403, "{response}");
	assert_eq!(response["errcode"], "M_THREEPID_DENIED");
	assert!(
		services
			.threepid
			.user_id_for_email("add@blocked.test")
			.await?
			.is_none()
	);

	let sid = seed(services, "allowed@notblocked.test").await?;

	sleep(PAUSE).await;

	let body = json!({
		"username": "allowed_registration", "password": "registration-test-password",
		"inhibit_login": true,
		"auth": {"type": "m.login.email.identity",
			"threepid_creds": {"sid": sid, "client_secret": SECRET}},
	});

	let response = http
		.post(format!("{base}/_matrix/client/v3/register"))
		.json(&body)
		.send()
		.await?;

	let (status, response) = decode(response).await?;

	assert_eq!(status, 200, "{response}");
	assert!(
		services
			.threepid
			.user_id_for_email("allowed@notblocked.test")
			.await?
			.is_some()
	);

	let registered =
		UserId::parse_with_server_name("allowed_registration", services.globals.server_name())?;

	assert_validated_earlier(services, &registered).await;

	amend(services, closed)?;

	for email in ["free@notblocked.test", "allowed@notblocked.test", "d@blocked.test"] {
		let path = "register/email/requestToken";
		let (status, response) = request_token(&http, base, path, email).await?;

		assert_eq!(status, 403, "{email}: {response}");
		assert_eq!(response["error"], "M_FORBIDDEN: Registration has been disabled.");
	}

	Ok(())
}

/// An address added to an account keeps the time its link was opened.
///
/// The account's list tells that time apart from the time of adding.
#[tracing::instrument(level = "debug", skip_all)]
async fn adds_with_its_validation_time(
	services: &Services,
	http: &Client,
	base: &str,
	owner: &UserId,
) -> Result {
	let sid = seed(services, "added@notblocked.test").await?;

	sleep(PAUSE).await;

	let body = json!({
		"sid": sid, "client_secret": SECRET,
		"auth": {"type": "m.login.password", "password": "tuwunel-test-harness-password",
			"identifier": {"type": "m.id.user", "user": owner}},
	});

	let response = http
		.post(format!("{base}/_matrix/client/v3/account/3pid/add"))
		.bearer_auth(ACCESS_TOKEN)
		.json(&body)
		.send()
		.await?;

	let (status, response) = decode(response).await?;

	assert_eq!(status, 200, "{response}");
	assert_validated_earlier(services, owner).await;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_validated_earlier(services: &Services, user_id: &UserId) {
	let bindings: Vec<_> = services
		.threepid
		.get_bindings(user_id)
		.collect()
		.await;

	assert_eq!(bindings.len(), 1, "{bindings:?}");

	for binding in bindings {
		assert!(binding.validated_at < binding.added_at, "{binding:?}");
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn request_token(
	http: &Client,
	base: &str,
	path: &str,
	email: &str,
) -> Result<(u16, Value)> {
	let body = json!({"email": email, "client_secret": SECRET, "send_attempt": 1});
	let response = http
		.post(format!("{base}/_matrix/client/v3/{path}"))
		.json(&body)
		.send()
		.await?;

	decode(response).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn decode(response: Response) -> Result<(u16, Value)> {
	let status = response.status().as_u16();
	let body = response.json().await?;

	Ok((status, body))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn seed(services: &Services, email: &str) -> Result<String> {
	let pending = services
		.threepid
		.create_or_reuse_pending(SECRET, Medium::Email, email, 1, Duration::from_mins(5))
		.await?;

	let token = pending
		.token_to_send
		.as_deref()
		.expect("fresh token");

	services
		.threepid
		.validate_pending_token(&pending.sid, SECRET, token)
		.await?;

	Ok(pending.sid)
}

fn closed(mut config: Config) -> Config {
	config.registration.enable = false;
	config
}
