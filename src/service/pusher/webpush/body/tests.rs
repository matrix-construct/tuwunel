use std::iter::once;

use ruma::{
	OwnedRoomId,
	api::push_gateway::send_event_notification::v1::{Device, Notification, NotificationCounts},
	events::TimelineEventType,
	owned_event_id, owned_room_id, owned_user_id,
	push::{HighlightTweakValue, SoundTweakValue, Tweak},
	serde::JsonObject,
	uint,
};
use serde_json::{Value as JsonValue, from_slice, json, to_vec, value::to_raw_value};
use tuwunel_core::Result;

use super::encode;

// The largest plaintext RFC 8291 §4 allows in one 4096-byte record.
const LIMIT: usize = 3993;

// The largest `default_payload`, serialized, a registration accepts.
const PAYLOAD_MAX: usize = 1024;

const APP_ID: &str = "org.example.app";

// An uncompressed P-256 public key, as a Web Push subscription's pushkey.
const PUSHKEY: &str =
	"BNcRdreALRFXTkOOUHK1EtK2wtaz5Ry4YfYCA_0QTpQtUbVlUls0VJXg7A8u-Ts1XbjhazAkj7I99e8QcYP7DkM";

/// A full notice carries the notification's fields flat, the counts both at the
/// top and nested, the `default_payload`, and the device with its tweaks.
///
/// Web Push clients read `unread` at the top, as push gateways hand it on.
#[test]
fn flat_fields_and_nested_counts() -> Result {
	let body =
		decoded(&notification(&json!({"msgtype": "m.text", "body": "hi"}), tweaked())?, false)?;

	assert_eq!(body["event_id"], "$event:example.org");
	assert_eq!(body["room_id"], "!room:example.org");
	assert_eq!(body["type"], "m.room.message");
	assert_eq!(body["sender"], "@bob:example.org");
	assert_eq!(body["content"]["body"], "hi");
	assert_eq!(body["unread"], 3);
	assert_eq!(body["counts"], json!({"unread": 3}));
	assert_eq!(body["user_id"], "@alice:example.org");
	assert_eq!(body["devices"], tweaked_devices());

	Ok(())
}

/// Under the badge count opt-out the counts are left out.
///
/// A zero would clear the badge the client keeps itself.
#[test]
fn opt_out_omits_counts() -> Result {
	let notification = Notification {
		counts: NotificationCounts::default(),
		..notification(&json!({"body": "hi"}), tweaked())?
	};

	let body = decoded(&notification, false)?;

	assert!(body.get("counts").is_none(), "{body}");
	assert!(body.get("unread").is_none(), "{body}");

	Ok(())
}

/// A `default_payload` key never replaces one the notification sets.
///
/// The client's own keys ride along.
#[test]
fn payload_cannot_replace_the_notification() -> Result {
	let payload = json!({"event_id": "$forged", "unread": 99, "user_id": "@alice:example.org"});
	let data = data(&payload);
	let encoded = encode(&notification(&json!({"body": "hi"}), tweaked())?, &data, false)?;
	let body: JsonValue = from_slice(&encoded)?;

	assert_eq!(body["event_id"], "$event:example.org");
	assert_eq!(body["unread"], 3);
	assert_eq!(body["user_id"], "@alice:example.org");

	Ok(())
}

/// A `default_payload` cannot put back a field the format or the opt-out
/// leaves out.
///
/// An `event_id_only` client fetches the event only when `type` is absent.
#[test]
fn payload_cannot_restore_omitted_fields() -> Result {
	let payload = json!({
		"type": "m.room.message",
		"content": {"body": "forged"},
		"unread": 99,
		"counts": {"unread": 99},
		"devices": [{"app_id": "forged", "pushkey": "forged"}],
		"user_id": "@alice:example.org",
	});

	let notification = Notification {
		counts: NotificationCounts::default(),
		..notification(&json!({"body": "hi"}), identity())?
	};

	let encoded = encode(&notification, &data(&payload), true)?;
	let body: JsonValue = from_slice(&encoded)?;
	let expected = json!({
		"event_id": "$event:example.org",
		"room_id": "!room:example.org",
		"devices": [{"app_id": APP_ID, "pushkey": PUSHKEY}],
		"user_id": "@alice:example.org",
	});

	assert_eq!(body, expected);

	Ok(())
}

/// An `event_id_only` notice keeps the IDs, the counts, the device and the
/// payload.
///
/// It leaves out `type`, whose absence tells the client to fetch the event.
#[test]
fn event_id_only_has_no_type() -> Result {
	let body = decoded(&notification(&json!({"body": "hi"}), identity())?, true)?;
	let keys: Vec<&str> = body
		.as_object()
		.into_iter()
		.flat_map(JsonObject::keys)
		.map(String::as_str)
		.collect();

	assert_eq!(keys, ["counts", "devices", "event_id", "room_id", "unread", "user_id"]);
	assert_eq!(body["devices"], identity_devices());

	Ok(())
}

/// A message body too long for one record is cut by the excess on a character
/// boundary.
///
/// The notice keeps `type`, so the client shows the shortened body, and the
/// device keeps its sound and highlight tweaks.
#[test]
fn long_body_cut_on_a_character_boundary() -> Result {
	let long = "\u{1F600}".repeat(2560);
	let encoded = encoded(&notification(&json!({"body": long}), tweaked())?, false)?;
	let body: JsonValue = from_slice(&encoded)?;
	let kept = body["content"]["body"]
		.as_str()
		.unwrap_or_default();

	let len = encoded.len();

	assert!(len <= LIMIT, "{len}");
	assert!(len > LIMIT.saturating_sub(4), "{len}");
	assert!(long.starts_with(kept), "the body is a prefix of the original");
	assert_eq!(body["type"], "m.room.message");
	assert_eq!(body["devices"], tweaked_devices());

	Ok(())
}

/// A one-byte character body is cut to exactly the limit.
///
/// Each ASCII character takes one byte, so the cut needs no boundary
/// adjustment.
#[test]
fn ascii_body_cut_to_the_limit() -> Result {
	let encoded =
		encoded(&notification(&json!({"body": "a".repeat(10_240)}), tweaked())?, false)?;

	assert_eq!(encoded.len(), LIMIT);

	Ok(())
}

/// A notice still too long once its body is cut keeps only the `event_id_only`
/// fields, its device without tweaks.
///
/// A push is never failed for its size; the client fetches the event instead.
#[test]
fn oversized_content_falls_back_to_event_id_only() -> Result {
	let content = json!({"body": "hi", "formatted_body": "b".repeat(10_240)});
	let encoded = encoded(&notification(&content, tweaked())?, false)?;
	let body: JsonValue = from_slice(&encoded)?;
	let len = encoded.len();

	assert!(len <= LIMIT, "{len}");
	assert!(body.get("type").is_none(), "{body}");
	assert!(body.get("content").is_none(), "{body}");
	assert_eq!(body["event_id"], "$event:example.org");
	assert_eq!(body["unread"], 3);
	assert_eq!(body["counts"], json!({"unread": 3}));
	assert_eq!(body["user_id"], "@alice:example.org");
	assert_eq!(body["devices"], identity_devices());

	Ok(())
}

/// A tweak too long for one record falls back like long content, and the
/// device keeps its identity.
///
/// The longest app ID, room ID and `default_payload` a registration allows
/// still fit beside it.
#[test]
fn oversized_tweak_keeps_device_identity() -> Result {
	// Each control character escapes to six bytes.
	let app_id = "\u{1}".repeat(64);
	let device = Device {
		tweaks: vec![Tweak::Sound("s".repeat(10_240).into())],
		..Device::new(app_id.clone(), PUSHKEY.to_owned())
	};

	let room_id = OwnedRoomId::try_from(format!("!{}:example.org", "r".repeat(242)))?;
	let notification = Notification {
		event_id: Some(owned_event_id!("$abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ")),
		room_id: Some(room_id),
		..notification(&json!({"body": "hi"}), device)?
	};

	let filler = "f".repeat(PAYLOAD_MAX.saturating_sub(r#"{"filler":""}"#.len()));
	let payload = json!({"filler": filler});
	let encoded = encode(&notification, &data(&payload), false)?;
	let body: JsonValue = from_slice(&encoded)?;
	let len = encoded.len();

	assert_eq!(to_vec(&payload)?.len(), PAYLOAD_MAX);
	assert!(len <= LIMIT, "{len}");
	assert!(body.get("type").is_none(), "{body}");
	assert_eq!(body["filler"], filler);
	assert_eq!(body["devices"], json!([{"app_id": app_id, "pushkey": PUSHKEY}]));

	Ok(())
}

/// A badge notice carries the counts, flat and nested, and the payload.
///
/// The payload names the account, so a client with several can tell them
/// apart, and the device names the pusher.
#[test]
fn badge_carries_counts_and_payload() -> Result {
	let notification = Notification {
		counts: NotificationCounts::new_explicit(Some(uint!(0)), None),
		..Notification::new(vec![identity()])
	};

	let body = decoded(&notification, false)?;
	let expected = json!({
		"counts": {"unread": 0},
		"devices": [{"app_id": APP_ID, "pushkey": PUSHKEY}],
		"unread": 0,
		"user_id": "@alice:example.org",
	});

	assert_eq!(body, expected);

	Ok(())
}

fn decoded(notification: &Notification, event_id_only: bool) -> Result<JsonValue> {
	Ok(from_slice(&encoded(notification, event_id_only)?)?)
}

fn encoded(notification: &Notification, event_id_only: bool) -> Result<Vec<u8>> {
	let data = data(&json!({"user_id": "@alice:example.org"}));

	encode(notification, &data, event_id_only)
}

fn data(payload: &JsonValue) -> JsonObject {
	once(("default_payload".to_owned(), payload.clone())).collect()
}

fn notification(content: &JsonValue, device: Device) -> Result<Notification> {
	Ok(Notification {
		event_id: Some(owned_event_id!("$event:example.org")),
		room_id: Some(owned_room_id!("!room:example.org")),
		event_type: Some(TimelineEventType::RoomMessage),
		sender: Some(owned_user_id!("@bob:example.org")),
		content: Some(to_raw_value(content)?),
		counts: NotificationCounts::new_explicit(Some(uint!(3)), None),
		..Notification::new(vec![device])
	})
}

fn tweaked() -> Device {
	let tweaks = vec![
		Tweak::Sound(SoundTweakValue::Default),
		Tweak::Highlight(HighlightTweakValue::Yes),
	];

	Device { tweaks, ..identity() }
}

fn identity() -> Device { Device::new(APP_ID.to_owned(), PUSHKEY.to_owned()) }

fn tweaked_devices() -> JsonValue {
	json!([{
		"app_id": APP_ID,
		"pushkey": PUSHKEY,
		"tweaks": {"sound": "default", "highlight": true},
	}])
}

fn identity_devices() -> JsonValue { json!([{"app_id": APP_ID, "pushkey": PUSHKEY}]) }
