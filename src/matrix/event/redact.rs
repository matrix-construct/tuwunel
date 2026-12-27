use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, events::TimelineEventType,
	room_version_rules::RoomVersionRules, serde::Raw,
};
use serde::Deserialize;
use serde_json::{from_str, value::RawValue as RawJsonValue};

use super::Event;
use crate::pdu::Content;

/// The event a redaction's content names.
///
/// Read alone everywhere a target is checked, applied or served, so another
/// malformed field cannot hide it from one of them.
#[derive(Debug, Deserialize)]
pub struct RedactionTarget {
	/// The event the content names, if any.
	pub redacts: Option<OwnedEventId>,
}

/// Copies the `redacts` property of the event to the `content` dict and
/// vice-versa.
///
/// This follows the specification's
/// [recommendation](https://spec.matrix.org/v1.10/rooms/v11/#moving-the-redacts-property-of-mroomredaction-events-to-a-content-property):
///
/// > For backwards-compatibility with older clients, servers should add a
/// > redacts property to the top level of m.room.redaction events in when
/// > serving such events over the Client-Server API.
///
/// > For improved compatibility with newer clients, servers should add a
/// > redacts property to the content of m.room.redaction events in older
/// > room versions when serving such events over the Client-Server API.
#[must_use]
pub(super) fn copy<E: Event>(event: &E) -> (Option<OwnedEventId>, Content) {
	if *event.event_type() != TimelineEventType::RoomRedaction {
		return (
			event.redacts().map(ToOwned::to_owned),
			Content::from_raw_value(event.content()),
		);
	}

	let Ok(RedactionTarget { redacts }) = event.get_content() else {
		return (
			event.redacts().map(ToOwned::to_owned),
			Content::from_raw_value(event.content()),
		);
	};

	match (redacts, event.redacts()) {
		| (None, Some(redacts)) =>
			(Some(redacts.to_owned()), with_target(event.content(), redacts)),
		| (redacts, _) => (redacts, Content::from_raw_value(event.content())),
	}
}

/// Adds the target to a redaction's content, keeping every other field.
///
/// Content that is not canonical JSON cannot be served, so it stays as it is
/// for the formatter to leave out.
fn with_target(content: &RawJsonValue, redacts: &EventId) -> Content {
	from_str(content.get())
		.and_then(|content| Raw::new(&naming(content, redacts.as_str().into())))
		.unwrap_or_else(|_| Content::from_raw_value(content))
}

/// Copies the target of a stored redaction, as `redacted_because` holds one,
/// to whichever of its two places lacks it.
///
/// Two different targets both stay as they were sent.
#[must_use]
pub(super) fn copy_stored(redaction: CanonicalJsonObject) -> CanonicalJsonObject {
	let Some(content) = redaction
		.get("content")
		.and_then(CanonicalJsonValue::as_object)
	else {
		return redaction;
	};

	match (redaction.get("redacts"), content.get("redacts")) {
		| (None, Some(target @ CanonicalJsonValue::String(_))) => {
			let target = target.clone();

			naming(redaction, target)
		},
		| (Some(target), None) => {
			let target = target.clone();

			naming_nested(redaction, target)
		},
		| _ => redaction,
	}
}

fn naming_nested(
	mut redaction: CanonicalJsonObject,
	target: CanonicalJsonValue,
) -> CanonicalJsonObject {
	if let Some(CanonicalJsonValue::Object(content)) = redaction.get_mut("content") {
		content.insert("redacts".into(), target);
	}

	redaction
}

fn naming(mut object: CanonicalJsonObject, target: CanonicalJsonValue) -> CanonicalJsonObject {
	object.insert("redacts".into(), target);
	object
}

#[must_use]
pub(super) fn is_redacted<E: Event>(event: &E) -> bool {
	let Some(unsigned) = event.unsigned() else {
		return false;
	};

	let Ok(unsigned) = ExtractRedactedBecause::deserialize(unsigned) else {
		return false;
	};

	unsigned.redacted_because.is_some()
}

#[must_use]
pub(super) fn redacts_id<E: Event>(
	event: &E,
	room_rules: &RoomVersionRules,
) -> Option<OwnedEventId> {
	if *event.kind() != TimelineEventType::RoomRedaction {
		return None;
	}

	if room_rules.redaction.content_field_redacts {
		event
			.get_content()
			.ok()
			.and_then(|RedactionTarget { redacts }| redacts)
	} else {
		event.redacts().map(ToOwned::to_owned)
	}
}

#[derive(Deserialize)]
struct ExtractRedactedBecause {
	redacted_because: Option<serde::de::IgnoredAny>,
}

#[cfg(test)]
mod tests {
	use ruma::{
		CanonicalJsonObject, event_id, events::AnyTimelineEvent,
		room_version_rules::RoomVersionRules, serde::Raw,
	};
	use serde_json::{Value, from_value, json, to_value};

	use super::copy_stored;
	use crate::{Event, PduEvent};

	#[test]
	fn a_served_redaction_keeps_its_content_and_names_its_target_twice() {
		let content = json!({ "reason": 5, "org.example.note": { "kept": true } });
		let served = served(json!({ "redacts": "$target", "content": content }));

		assert_eq!(served["redacts"], "$target", "{served}");
		assert_eq!(served["content"]["redacts"], "$target", "{served}");
		assert_eq!(served["content"]["reason"], 5, "{served}");
		assert_eq!(served["content"]["org.example.note"], json!({ "kept": true }), "{served}");
	}

	#[test]
	fn a_malformed_reason_hides_no_target() {
		let content = json!({ "redacts": "$target", "reason": 5 });
		let event = redaction(json!({ "content": content }));

		assert_eq!(event.redacts_id(&RoomVersionRules::V11), Some(event_id!("$target").into()));
	}

	#[test]
	fn a_nested_redaction_names_its_target_twice() {
		let both = json!({ "redacts": "$target", "content": { "redacts": "$target", "a": 1 } });

		for nested in [
			both.clone(),
			json!({ "redacts": "$target", "content": { "a": 1 } }),
			json!({ "content": { "redacts": "$target", "a": 1 } }),
		] {
			let unsigned = json!({ "redacted_because": nested });
			let served = served(json!({ "content": {}, "unsigned": unsigned }));

			assert_eq!(served["unsigned"]["redacted_because"], both, "{nested}");
		}
	}

	#[test]
	fn no_target_is_made_up_or_replaced() {
		for redaction in [
			json!({ "content": {} }),
			json!({ "content": { "redacts": 5 } }),
			json!({ "redacts": "$target" }),
			json!({ "redacts": "$target", "content": { "redacts": "$other" } }),
		] {
			let stored: CanonicalJsonObject =
				from_value(redaction.clone()).expect("redaction is canonical");

			let copied = to_value(copy_stored(stored)).expect("redaction serializes");

			assert_eq!(copied, redaction);
		}
	}

	fn served(fields: Value) -> Value {
		let served: Raw<AnyTimelineEvent> = redaction(fields).to_format();

		served
			.deserialize_as_unchecked()
			.expect("event is JSON")
	}

	fn redaction(fields: Value) -> PduEvent {
		let mut event = json!({
			"type": "m.room.redaction",
			"event_id": "$redaction",
			"room_id": "!room:localhost",
			"sender": "@alice:localhost",
			"origin_server_ts": 1,
			"depth": 1,
			"prev_events": [],
			"auth_events": [],
			"hashes": { "sha256": "" },
		});

		if let (Value::Object(event), Value::Object(fields)) = (&mut event, fields) {
			event.extend(fields);
		}

		from_value(event).expect("event is a PDU")
	}
}
