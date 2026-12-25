#![cfg(test)]

use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Err, Result};
use tuwunel_service::Services;

use self::{client::register, fixture::boot};

#[expect(
	dead_code,
	reason = "Only registration and listener readiness are shared with the client API harness."
)]
mod client;

mod fixture;

const TOKEN: &str = "query-string-token-test-device-token";

/// An access token in the query string authenticates nothing (MSC4127).
///
/// The same token in the `Authorization` header is the positive control, so
/// the refusal is the transport's and not the token's.
#[test]
fn query_string_token_is_refused() -> Result {
	boot("query-string-token", ["logging.enable=false"], exercise)
}

/// With no mail relay, every route that needs one says that the medium is not
/// supported (MSC4178).
///
/// A signed-out password change has no proof to offer then, so it asks for the
/// token as any other request does.
#[test]
fn email_routes_name_the_unsupported_medium() -> Result {
	boot("email-medium-off", ["logging.enable=false"], email_off)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn email_off(services: &Services, base: &str) -> Result {
	register(services, "emailoff", TOKEN).await?;

	let post = |path: &str| {
		services
			.client
			.clients
			.default
			.post(format!("{base}/_matrix/client/v3/{path}"))
	};

	let request =
		json!({ "email": "a@example.test", "client_secret": "secret", "send_attempt": 1 });

	let requests = [
		"account/3pid/email/requestToken",
		"account/password/email/requestToken",
		"register/email/requestToken",
	]
	.map(|path| (path, post(path).json(&request)));

	let add = post("account/3pid/add")
		.bearer_auth(TOKEN)
		.json(&json!({ "sid": "sid", "client_secret": "secret" }));

	for (path, request) in requests
		.into_iter()
		.chain([("account/3pid/add", add)])
	{
		let (status, body) = reply(request).await?;

		if status != StatusCode::BAD_REQUEST
			|| body["errcode"] != "M_THREEPID_MEDIUM_NOT_SUPPORTED"
		{
			return Err!("{path}: expected the unsupported medium, got {status}: {body}");
		}
	}

	let change = post("account/password").json(&json!({ "new_password": "changed" }));
	let (status, body) = reply(change).await?;

	if status != StatusCode::UNAUTHORIZED
		|| body["errcode"] != "M_MISSING_TOKEN"
		|| body.get("flows").is_some()
	{
		return Err!("expected a plain 401 M_MISSING_TOKEN, got {status}: {body}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "querytoken", TOKEN).await?;
	let http = &services.client.clients.default;
	let whoami = format!("{base}/_matrix/client/v3/account/whoami");

	let query = http
		.get(&whoami)
		.query(&[("access_token", TOKEN)]);

	let (status, body) = reply(query).await?;

	if status != StatusCode::UNAUTHORIZED || body["errcode"] != "M_MISSING_TOKEN" {
		return Err!("expected 401 M_MISSING_TOKEN for a query token, got {status}: {body}");
	}

	let (status, body) = reply(http.get(&whoami).bearer_auth(TOKEN)).await?;

	if status != StatusCode::OK || body["user_id"] != user_id.as_str() {
		return Err!("expected 200 for the same token as a header, got {status}: {body}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn reply(request: RequestBuilder) -> Result<(StatusCode, Value)> {
	let response = request.send().await?;
	let status = response.status();
	let body = response.json().await?;

	Ok((status, body))
}
