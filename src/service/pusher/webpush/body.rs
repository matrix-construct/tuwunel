//! Shapes the plaintext of a Web Push notice.
//!
//! The plaintext must fit one encrypted record, so a notice too long for it is
//! shortened, never refused.

#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, iter::once};

use ruma::{api::push_gateway::send_event_notification::v1::Notification, serde::JsonObject};
use serde_json::{Value as JsonValue, to_value, to_vec};
use tuwunel_core::{Err, Result, utils::webpush::MAX_PLAINTEXT};

/// A notice's fields, borrowed from the notification and the pusher's data.
///
/// The caller owns any shortened content until serialization finishes.
type Fields<'a> = BTreeMap<&'a str, &'a JsonValue>;

/// The notification fields an `event_id_only` notice keeps.
///
/// The counts also go at the top, and the `default_payload` beside them, in
/// either format.
const EVENT_ID_ONLY: [&str; 4] = ["event_id", "room_id", "counts", "devices"];

/// The keys only the server sets in a notice, whether or not it sends them.
///
/// They are the push gateway notification's fields and the counts at the top,
/// so a client's `default_payload` cannot put back a field a format or the
/// badge count opt-out leaves out.
const RESERVED: [&str; 14] = [
	"event_id",
	"room_id",
	"type",
	"sender",
	"sender_display_name",
	"room_name",
	"room_alias",
	"user_is_target",
	"prio",
	"content",
	"counts",
	"devices",
	"unread",
	"missed_calls",
];

/// Serializes a notification as the plaintext of a Web Push notice.
///
/// The notification's fields go out flat, its counts both nested and at the
/// top, beside the pusher's `default_payload`, which sets none of them.
/// A plaintext past [`MAX_PLAINTEXT`] has its message body cut by the excess,
/// and when that is not enough keeps only what `event_id_only` sends, its
/// device without tweaks, which a registered `default_payload` always leaves
/// room for.
///
/// # Errors
///
/// The notification does not serialize as an object.
pub(in super::super) fn encode(
	notification: &Notification,
	data: &JsonObject,
	event_id_only: bool,
) -> Result<Vec<u8>> {
	let JsonValue::Object(fields) = to_value(notification)? else {
		return Err!("A push notification did not serialize as an object.");
	};

	let payload = data
		.get("default_payload")
		.and_then(JsonValue::as_object);

	let full = flat(&fields, payload, event_id_only);
	let encoded = to_vec(&full)?;
	let Some(excess) = encoded
		.len()
		.checked_sub(MAX_PLAINTEXT)
		.filter(|&excess| excess > 0)
	else {
		return Ok(encoded);
	};

	let content = full
		.get("content")
		.and_then(|content| shortened(content, excess));

	let shortened = content
		.as_ref()
		.map(|content| to_vec(&with_content(full, content)))
		.transpose()?
		.filter(|encoded| encoded.len().le(&MAX_PLAINTEXT));

	match shortened {
		| Some(encoded) => Ok(encoded),
		| None => Ok(to_vec(&flat(&untweaked(fields), payload, true))?),
	}
}

/// The notice's fields: the notification's own, its counts at the top, and the
/// payload's other keys.
///
/// The devices are the notification's, never the client's.
fn flat<'a>(
	fields: &'a JsonObject,
	payload: Option<&'a JsonObject>,
	event_id_only: bool,
) -> Fields<'a> {
	let counts = fields
		.get("counts")
		.and_then(JsonValue::as_object)
		.into_iter()
		.flatten();

	let own = fields
		.iter()
		.filter(|(key, _)| !event_id_only || EVENT_ID_ONLY.contains(&key.as_str()));

	let payload = payload
		.into_iter()
		.flatten()
		.filter(|(key, _)| !RESERVED.contains(&key.as_str()));

	counts
		.chain(own)
		.chain(payload)
		.map(borrowed)
		.collect()
}

fn borrowed<'a>((key, value): (&'a String, &'a JsonValue)) -> (&'a str, &'a JsonValue) {
	(key.as_str(), value)
}

/// The content with its message body cut by `excess` bytes, on a character
/// boundary.
///
/// None when there is no message body that long.
fn shortened(content: &JsonValue, excess: usize) -> Option<JsonValue> {
	let fields = content.as_object()?;
	let body = fields.get("body")?.as_str()?;
	let kept = body.len().checked_sub(excess)?;
	let body = body.get(..body.floor_char_boundary(kept))?;
	let others = fields
		.iter()
		.filter(|(key, _)| *key != "body")
		.map(|(key, value)| (key.clone(), value.clone()));

	let content = others
		.chain(once(("body".to_owned(), body.into())))
		.collect();

	JsonValue::Object(content).into()
}

fn with_content<'a>(mut fields: Fields<'a>, content: &'a JsonValue) -> Fields<'a> {
	fields.insert("content", content);
	fields
}

/// The notification's fields with the tweaks taken off its devices.
///
/// A sound or custom tweak may be of any length, which a notice kept to the
/// `event_id_only` fields must not carry.
fn untweaked(mut fields: JsonObject) -> JsonObject {
	fields
		.get_mut("devices")
		.and_then(JsonValue::as_array_mut)
		.into_iter()
		.flatten()
		.filter_map(JsonValue::as_object_mut)
		.for_each(|device| {
			device.remove("tweaks");
		});

	fields
}
