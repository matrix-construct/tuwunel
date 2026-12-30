//! Cross-signing key uploads for the tests that declare this module by path.
//!
//! It is separate from the client harness so that binaries without these
//! uploads carry no dead code. A binary that declares it must also declare the
//! client harness, for `Client`.

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::UserId};

use super::client::{Client, PASSWORD};

/// Uploads cross-signing keys and returns the status with the answer.
///
/// A refusal comes back as its status and body, not as an error.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn upload(client: &Client<'_>, body: &Value) -> Result<(StatusCode, Value)> {
	let url = client.url("keys/device_signing/upload");
	let response = client.request(Method::POST, &url, body).await?;

	let status = response.status();
	let answer = response.json().await?;

	Ok((status, answer))
}

/// The user's own cross-signing keys as `/keys/query` answers them, by the
/// names an upload gives them.
///
/// A key the answer lacks is left out.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn served(client: &Client<'_>, user_id: &UserId) -> Result<Value> {
	let user_id = user_id.as_str();
	let query = json!({"device_keys": {user_id: []}});
	let answer = client.post("keys/query", &query).await?;
	let names = ["master_key", "self_signing_key", "user_signing_key"];

	let keys = names
		.into_iter()
		.filter_map(|name| {
			let key = answer.get(format!("{name}s"))?.get(user_id)?;

			Some((name.to_owned(), key.clone()))
		})
		.collect();

	Ok(keys)
}

/// The password stage of a registered user.
///
/// `challenge` is the answer that asked for it, whose session it completes.
pub(crate) fn password_auth(user_id: &UserId, challenge: &Value) -> Value {
	json!({"type": "m.login.password", "password": PASSWORD,
		"identifier": {"type": "m.id.user", "user": user_id},
		"session": challenge["session"]})
}

pub(crate) fn with_field(body: &Value, field: &str, value: Value) -> Value {
	let mut body = body.clone();

	body[field] = value;
	body
}
