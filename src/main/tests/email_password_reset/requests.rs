//! These scenarios check email verification requests.
//!
//! The test's own SMTP listener takes the messages, so it shows whether one was
//! sent.

use std::net::TcpListener;

use futures::future::join;
use reqwest::Client;
use serde_json::Value;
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
