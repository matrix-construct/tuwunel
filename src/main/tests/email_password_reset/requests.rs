//! These scenarios check email verification requests and signed-out password
//! changes without a proof.
//!
//! The test's own SMTP listener takes the messages, so it shows whether one was
//! sent.

use std::net::TcpListener;

use futures::future::join;
use reqwest::Client;
use serde_json::{Value, json};
use tuwunel_core::Result;

use super::{
	http::{drop_connection, request_token_failure},
	scenarios::{A_EMAIL_VARIANT, CLIENT_SECRET},
};

/// A relay that drops the connection took no message, so the request fails.
///
/// The next capture confirms that repeating the same attempt sends the message.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn dropped_send_is_not_sent(
	client: &Client,
	base: &str,
	relay: &TcpListener,
) -> Result {
	let request = request_token_failure(client, base, A_EMAIL_VARIANT, CLIENT_SECRET);
	let (response, dropped) = join(request, drop_connection(relay)).await;
	let (status, body) = response?;

	dropped?;
	assert_eq!(status, 400, "requestToken over a dropped connection: {body}");
	assert!(body.contains("Failed to send email"), "{body}");

	Ok(())
}

/// The same attempt answers the same session and sends nothing.
///
/// The relay has stopped listening by now, so an attempt to send would fail.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn repeats_without_mail(client: &Client, base: &str, sid: &str) -> Result {
	let (status, body) =
		request_token_failure(client, base, A_EMAIL_VARIANT, CLIENT_SECRET).await?;

	assert_eq!(status, 200, "repeated requestToken: {body}");

	let body: Value = serde_json::from_str(&body)?;

	assert_eq!(body["sid"], sid, "the repeat answered another session");

	Ok(())
}

/// A signed-out password change without a proof receives the email flow.
///
/// Nothing has failed yet, so the answer carries no error code. The password is
/// too short, which nobody is told before the proof.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn asks_for_a_proof(client: &Client, base: &str) -> Result {
	let response = client
		.post(format!("{base}/_matrix/client/v3/account/password"))
		.header("connection", "close")
		.json(&json!({ "new_password": "seven77" }))
		.send()
		.await?;

	let status = response.status().as_u16();
	let body: Value = response.json().await?;

	assert_eq!(status, 401, "signed-out password change: {body}");
	assert!(body.get("errcode").is_none(), "nothing has failed yet: {body}");
	offers_email(&body);

	Ok(())
}

/// Checks that an answer offers the email proof as the only flow.
///
/// The proof travels whole in each request, so the answer names no session.
pub(super) fn offers_email(body: &Value) {
	assert_eq!(body["flows"], json!([{ "stages": ["m.login.email.identity"] }]), "{body}");
	assert_eq!(body["params"], json!({}), "{body}");
	assert!(body.get("session").is_none(), "{body}");
}
