//! Shares what the Web Push boot tests need: the harness each case runs in,
//! and the requests and checks of a registration.
//!
//! Each test boots its own server and push service and runs its cases through
//! one `Harness`, so a case takes exactly the pushes it caused.

use axum::http::{
	HeaderName, Method, StatusCode,
	header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE},
};
use serde_json::{Value, from_slice, json};
use tuwunel_core::{Result, err, ruma::OwnedUserId, utils::webpush::Receiver};
use tuwunel_service::Services;

use super::{
	client::Client,
	push_service::{Captured, PushService},
};

/// Holds a request's status, with the errcode of a refusal.
pub(super) type Answer = (StatusCode, Option<String>);

pub(super) const APP_ID: &str = "org.example.web";

pub(super) const ENDPOINT: &str = "/up1?up=1";

// The endpoint a moved subscription sends to.
pub(super) const MOVED: &str = "/up2?up=1";

pub(super) struct Harness<'a> {
	pub(super) services: &'a Services,
	pub(super) alice: Client<'a>,
	pub(super) alice_id: OwnedUserId,
	pub(super) bob: Client<'a>,
	pub(super) push: PushService,
}

pub(super) fn with(mut body: Value, key: &str, value: Value) -> Value {
	body[key] = value;
	body
}

/// Takes the next push, checks it is an activation push to the subscription at
/// `path`, and returns its token.
///
/// The plaintext is exactly the app and the token, and the `Authorization`
/// header is a VAPID token naming the server's public key.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn activation(
	h: &mut Harness<'_>,
	subscription: &Receiver,
	path: &str,
) -> Result<String> {
	let push = h.push.next().await?;
	let public = h
		.services
		.pusher
		.vapid_public_key()
		.ok_or_else(|| err!("Web Push is off"))?;

	let authorization = header(&push, &AUTHORIZATION);
	let challenge: Value = from_slice(&subscription.decrypt(&push.body)?)?;
	let token = challenge["ack_token"]
		.as_str()
		.unwrap_or_default()
		.to_owned();

	assert_eq!(push.method, Method::POST);
	assert_eq!(push.target(), path);
	assert_eq!(header(&push, &CONTENT_ENCODING), "aes128gcm");
	assert_eq!(header(&push, &CONTENT_TYPE), "application/octet-stream");
	assert_eq!(header(&push, &HeaderName::from_static("ttl")), "300");
	assert_eq!(header(&push, &HeaderName::from_static("urgency")), "high");
	assert!(authorization.starts_with("vapid t="), "{authorization}");
	assert!(authorization.ends_with(&format!(", k={public}")), "{authorization}");
	assert_eq!(challenge, json!({ "app_id": APP_ID, "ack_token": token }));
	assert_eq!(token.len(), 32, "{token}");
	assert!(token.bytes().all(|b| b.is_ascii_alphanumeric()), "{token}");

	Ok(token)
}

/// Acknowledges a token as alice, and checks the pusher now lists as
/// activated.
///
/// The listing reads the acknowledgement back from the pusher's row.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn activate(h: &Harness<'_>, pushkey: &str, token: &str) -> Result {
	assert_eq!(ack(&h.alice, APP_ID, token).await?, (StatusCode::OK, None));
	assert_eq!(activated(&h.alice, pushkey).await?, Some(json!(true)));

	Ok(())
}

/// Posts an acknowledgement as this client.
///
/// It returns the status, with the errcode of a refusal.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn ack(client: &Client<'_>, app_id: &str, token: &str) -> Result<Answer> {
	let url = client.client_url("unstable/org.matrix.msc4174/", "pushers/ack");
	let body = json!({ "app_id": app_id, "ack_token": token });

	answer(client, &url, &body).await
}

/// Reads the `activated` the listing reports for one of this client's pushers.
///
/// `None` when the listing omits the pusher or its `activated` field.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn activated(client: &Client<'_>, pushkey: &str) -> Result<Option<Value>> {
	let listed = client.get("pushers").await?;
	let activated = listed["pushers"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|listed| listed["pushkey"] == pushkey)
		.and_then(|listed| listed.get("activated").cloned());

	Ok(activated)
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn row(h: &Harness<'_>, pushkey: &str) -> Result<Value> {
	let row = h.services.db["senderkey_pusher"]
		.qry(&(&h.alice_id, pushkey))
		.await?;

	Ok(from_slice(&row)?)
}

/// Posts a registration as this client.
///
/// It returns the status, with the errcode of a refusal.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn set(client: &Client<'_>, body: &Value) -> Result<Answer> {
	answer(client, &client.url("pushers/set"), body).await
}

/// Posts a body to a URL as this client.
///
/// It returns the status, with the errcode of a refusal.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn answer(client: &Client<'_>, url: &str, body: &Value) -> Result<Answer> {
	let response = client.post_url(url, body).await?;

	let status = response.status();
	let answer: Value = response.json().await?;
	let errcode = answer["errcode"].as_str().map(ToOwned::to_owned);

	Ok((status, errcode))
}

pub(super) fn web_push(kind: &str, subscription: &Receiver, url: &str) -> Value {
	let data = json!({ "url": url, "auth": subscription.auth() });

	pusher(kind, &subscription.pushkey(), &data)
}

pub(super) fn pusher(kind: &str, pushkey: &str, data: &Value) -> Value {
	json!({
		"kind": kind,
		"app_id": APP_ID,
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Browser",
		"lang": "en",
		"data": data,
	})
}

pub(super) fn header<'a>(push: &'a Captured, name: &HeaderName) -> &'a str {
	push.headers
		.get(name)
		.and_then(|value| value.to_str().ok())
		.unwrap_or_default()
}
