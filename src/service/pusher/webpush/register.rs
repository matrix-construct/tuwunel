//! Registering a Web Push pusher: what makes a subscription deliverable, the
//! activation its row records, and the activation push.
//!
//! A new subscription receives no notifications until the client acknowledges
//! the activation token pushed to it, which proves the client receives pushes
//! there.

use std::{ops::Not, time::Duration};

use ruma::{
	UserId,
	api::client::push::{
		Pusher, PusherIds, PusherKind, WebPushPusherData, set_pusher::v3::PusherAction,
	},
	serde::Raw,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tuwunel_core::{
	Err, Result, debug_warn, err, implement,
	utils::{
		json::serialized_len,
		random_string,
		result::NotFound,
		time::{millis, now},
		webpush::Subscription,
	},
};
use tuwunel_database::deserialize_from_slice;
use url::Url;

use super::{
	super::{Service, kind_name},
	push::{Message, Verdict},
};

const KINDS: [&str; 2] = ["webpush", "org.matrix.msc4174.webpush"];

/// The largest `default_payload`, serialized, a Web Push pusher may register.
///
/// Each notification pushed carries it, so the cap leaves room for the
/// notification within the encrypted message's size limit.
const DEFAULT_PAYLOAD_MAX: usize = 1024;

/// How long an activation token stays valid.
///
/// The activation push's `TTL` is the same, since a push service delivering it
/// later would hand the client a lapsed token.
const TOKEN_LIFETIME: Duration = Duration::from_mins(5);

const TOKEN_LEN: usize = 32;

/// How long the activation push may take, its answer's body included.
///
/// A push service that has not answered by then is treated as any other
/// failure, and one whose body is still arriving keeps the status it sent.
const ACTIVATION_DEADLINE: Duration = Duration::from_secs(10);

/// The Web Push activation a pusher row records beside the pusher.
///
/// None of its keys is a field of the pusher, so no client can post one. Rows
/// of other kinds, and rows stored without it, record none, which reads as
/// not acknowledged.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(in super::super) struct Activation {
	/// Whether the client acknowledged a token pushed to the row's subscription.
	#[serde(rename = "webpush_acked", skip_serializing_if = "Not::not")]
	pub(in super::super) acked: bool,

	/// The token pushed to the subscription, awaiting acknowledgement.
	#[serde(
		rename = "webpush_token",
		skip_serializing_if = "Option::is_none"
	)]
	pub(in super::super) token: Option<String>,

	/// When the token lapses, in milliseconds since the epoch.
	#[serde(
		rename = "webpush_token_expires",
		skip_serializing_if = "Option::is_none"
	)]
	pub(in super::super) expires: Option<u64>,
}

/// The serialized activation push.
///
/// Its keys and punctuation take 28 bytes and the token 32, which leaves room
/// inline for an app ID's 64 bytes unless the app ID needs escaping.
type ChallengeJson<'a> = Raw<Challenge<'a>, 128>;

/// The activation push's plaintext, which the client posts back unchanged.
///
/// Only a client that decrypted a push to the subscription can know the token
/// it posts.
#[derive(Serialize)]
struct Challenge<'a> {
	app_id: &'a str,
	ack_token: &'a str,
}

/// Refuses a Web Push pusher this server cannot deliver to.
///
/// Delivery needs the VAPID key, an HTTPS URL the address checks allow, a
/// pushkey and secret that form a subscription, and a `default_payload` that
/// leaves room for the notification. A pusher named as a Web Push kind whose
/// data did not parse is refused too; every other kind passes.
#[implement(Service)]
pub(in super::super) fn check_webpush_pusher(&self, pushkey: &str, kind: &PusherKind) -> Result {
	let binding = match kind.web_push() {
		| Some(binding) => binding,
		| None if web_push_named(kind) =>
			return Err!(Request(InvalidParam(
				"A Web Push pusher needs a url and an auth secret."
			))),
		| None => return Ok(()),
	};

	if self.vapid_public_key().is_none() {
		return Err!(Request(InvalidParam("Web Push is not available on this server.")));
	}

	let url = Url::parse(&binding.url)
		.map_err(|e| err!(Request(InvalidParam("Web Push URL is not a valid URL: {e}"))))?;

	if url.scheme() != "https" {
		return Err!(Request(InvalidParam("Web Push URL is not an HTTPS URL.")));
	}

	self.services
		.client
		.check_url_host(&url)
		.map_err(|_| err!(Request(InvalidParam("Web Push URL is a forbidden address."))))?;

	Subscription::parse(pushkey, &binding.auth)?;

	check_default_payload(binding)
}

fn web_push_named(kind: &PusherKind) -> bool {
	kind_name(kind)
		.as_ref()
		.and_then(JsonValue::as_str)
		.is_some_and(|name| KINDS.contains(&name))
}

fn check_default_payload(binding: &WebPushPusherData) -> Result {
	let Some(payload) = binding.data.get("default_payload") else {
		return Ok(());
	};

	if !payload.is_object() || serialized_len(payload)? > DEFAULT_PAYLOAD_MAX {
		return Err!(Request(InvalidParam(
			"Web Push default_payload must be an object of at most {DEFAULT_PAYLOAD_MAX} bytes."
		)));
	}

	Ok(())
}

/// The activation to store with a pusher, given the row it replaces.
///
/// A Web Push pusher stays acknowledged when the row it replaces was
/// acknowledged for the same app, URL and secret. Otherwise it gets a fresh token.
/// A stored row that does not decode counts as unacknowledged, which costs the
/// client one more handshake. Every other kind records none.
///
/// # Errors
///
/// The row it replaces cannot be read.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(in super::super) async fn activation(
	&self,
	user_id: &UserId,
	pushkey: &str,
	action: &PusherAction,
) -> Result<Activation> {
	let PusherAction::Post(data) = action else {
		return Ok(Activation::default());
	};

	let Some(binding) = data.pusher.kind.web_push() else {
		return Ok(Activation::default());
	};

	let acked = self
		.db
		.senderkey_pusher
		.qry(&(user_id, pushkey))
		.await
		.present()?
		.is_some_and(|row| acknowledged(&row, &data.pusher.ids.app_id, binding));

	if acked {
		return Ok(Activation { acked, ..Activation::default() });
	}

	Ok(Activation {
		acked,
		token: Some(random_string(TOKEN_LEN)),
		expires: millis(now().saturating_add(TOKEN_LIFETIME)),
	})
}

/// Whether a stored row was acknowledged for the same app, URL and secret.
///
/// The activation decodes first, since a row awaiting acknowledgement needs no
/// more.
fn acknowledged(row: &[u8], app_id: &str, binding: &WebPushPusherData) -> bool {
	deserialize_from_slice(row).is_ok_and(|activation: Activation| activation.acked)
		&& deserialize_from_slice(row).is_ok_and(|pusher: Pusher| {
			pusher.ids.app_id == app_id
				&& pusher
					.kind
					.web_push()
					.is_some_and(|stored| same_binding(stored, binding))
		})
}

/// Whether two Web Push pushers send to one subscription: the same URL and
/// secret.
///
/// The pushkey, the subscription's public key, is the row's key, so the callers
/// compare pushers already stored under one pushkey.
pub(in super::super) fn same_binding(a: &WebPushPusherData, b: &WebPushPusherData) -> bool {
	a.url == b.url && a.auth == b.auth
}

/// Pushes a pusher's activation token to its subscription.
///
/// A push service that answers that the subscription is gone fails the
/// registration, deleting the pusher just stored while it still holds this
/// subscription. Any other failure is logged and leaves the pusher awaiting
/// activation, which the client recovers from by registering again.
///
/// # Errors
///
/// `M_INVALID_PARAM` when the push service answers that the subscription is
/// gone. A failure to read the pusher before deleting it is returned as is.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%sender,
	),
)]
pub(in super::super) async fn send_activation(
	&self,
	sender: &UserId,
	ids: &PusherIds,
	binding: &WebPushPusherData,
	token: &str,
) -> Result {
	let pushkey = ids.pushkey.as_str();
	let challenge = Challenge {
		app_id: ids.app_id.as_str(),
		ack_token: token,
	};

	let body: ChallengeJson<'_> = Raw::new(&challenge)?;
	let message = Message {
		body: body.json().get().as_bytes(),
		ttl: TOKEN_LIFETIME,
		urgent: true,
		deadline: ACTIVATION_DEADLINE,
	};

	let gone = self
		.push(pushkey, binding, message)
		.await
		.inspect_err(|error| debug_warn!(%error, "Activation push failed"))
		.is_ok_and(|verdict| verdict.eq(&Verdict::Gone));

	if !gone {
		return Ok(());
	}

	self.delete_pusher_if_bound(sender, pushkey, binding)
		.await?;

	Err!(Request(InvalidParam("The push service no longer accepts this subscription.")))
}

/// Decodes a stored pusher with the activation the server recorded for it.
///
/// A Web Push pusher is activated only when its row was acknowledged, whatever
/// `activated` the row stores. A pusher named as a Web Push kind whose data did
/// not parse cannot be pushed to, so it lists as not activated. Every other
/// kind reports none, and only a pusher of no known kind is serialized to tell.
///
/// # Errors
///
/// The row does not decode as a pusher.
pub(in super::super) fn decode_pusher(row: &[u8]) -> Result<Pusher> {
	let pusher: Pusher = deserialize_from_slice(row)?;
	let activated = match &pusher.kind {
		| PusherKind::Http(_) | PusherKind::Email(_) => None,
		| kind if kind.web_push().is_some() => deserialize_from_slice(row)
			.is_ok_and(|activation: Activation| activation.acked)
			.into(),
		| kind => web_push_named(kind).then_some(false),
	};

	Ok(Pusher { activated, ..pusher })
}
