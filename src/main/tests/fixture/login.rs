//! Password sign-in steps at `/login` for the boot tests.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use std::fmt::Display;

use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Err, Result, ruma::UserId};
use tuwunel_service::Services;

#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub(crate) async fn password_login(
	services: &Services,
	base: &str,
	user_id: &UserId,
	password: &str,
) -> Result<(StatusCode, Value)> {
	let body = password_body(user_id, password);

	login(services, base, &body).await
}

pub(crate) fn password_body(user_id: &UserId, password: &str) -> Value {
	json!({
		"type": "m.login.password",
		"identifier": {"type": "m.id.user", "user": user_id.localpart()},
		"password": password,
	})
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn login(
	services: &Services,
	base: &str,
	body: &Value,
) -> Result<(StatusCode, Value)> {
	send(post(services, base, "login", body)).await
}

pub(crate) fn post(services: &Services, base: &str, path: &str, body: &Value) -> RequestBuilder {
	services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/{path}"))
		.json(body)
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn send(request: RequestBuilder) -> Result<(StatusCode, Value)> {
	let response = request.send().await?;
	let status = response.status();
	let body: Value = response.json().await?;

	Ok((status, body))
}

pub(crate) fn expect_signed_in<Context>(
	context: Context,
	status: StatusCode,
	body: &Value,
) -> Result
where
	Context: Display,
{
	if status != StatusCode::OK || body["access_token"].as_str().is_none() {
		return Err!("{context}: expected 200 with an access token, got {status}: {body}");
	}

	Ok(())
}

pub(crate) fn expect_error<Context>(
	context: Context,
	status: StatusCode,
	body: &Value,
	expected: StatusCode,
	errcode: &str,
) -> Result
where
	Context: Display,
{
	if status != expected || body["errcode"] != errcode {
		return Err!("{context}: expected {expected} {errcode}, got {status}: {body}");
	}

	Ok(())
}
