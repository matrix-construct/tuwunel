//! Pushers a test registers directly, and the badge rows queued for them.
//!
//! A test inspects the push queue's rows in the database rather than a
//! gateway's requests: no test reaches the gateway these pushers name.

use futures::StreamExt;
use ruma::UserId;
use serde_json::{Value as JsonValue, json};
use tuwunel_core::utils::{ReadyExt, stream::TryIgnore};
use tuwunel_database::Json;

use crate::Services;

/// Registers an HTTP pusher for `user` under `pushkey`.
///
/// Its gateway URL is a reserved test domain, so a delivery attempt fails and
/// leaves the queued rows in place.
pub(crate) fn http_pusher(services: &Services, user: &UserId, pushkey: &str) {
	let data = json!({ "url": "https://gateway.test/_matrix/push/v1/notify" });

	put_pusher(services, user, "http", pushkey, &data);
}

/// Registers a pusher of `kind` for `user` under `pushkey`.
///
/// The row is written as the pusher route stores one, keyed by the user and
/// the pushkey, without the route's checks.
pub(crate) fn put_pusher(
	services: &Services,
	user: &UserId,
	kind: &str,
	pushkey: &str,
	data: &JsonValue,
) {
	let pusher = json!({
		"kind": kind,
		"app_id": "org.example.app",
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": pushkey,
		"lang": "en",
		"data": data,
	});

	services.db["senderkey_pusher"].put((user, pushkey), Json(pusher));
}

/// Counts the badge rows queued for `user`'s pusher under `pushkey`.
///
/// A badge row's value is the single byte `0x03`.
pub(crate) async fn badges(services: &Services, user: &UserId, pushkey: &str) -> usize {
	services.db["servernameevent_data"]
		.raw_stream_prefix(&queue_prefix(user, pushkey))
		.ignore_err()
		.ready_filter(|&(_, value)| value.eq(&[0x03]))
		.count()
		.await
}

/// The key prefix of every row queued for `user`'s pusher under `pushkey`.
///
/// The separator after the pushkey keeps one pushkey's prefix from matching
/// another pushkey that extends it.
pub(crate) fn queue_prefix(user: &UserId, pushkey: &str) -> Vec<u8> {
	[b"$", user.as_bytes(), &[0xFF], pushkey.as_bytes(), &[0xFF]].concat()
}
