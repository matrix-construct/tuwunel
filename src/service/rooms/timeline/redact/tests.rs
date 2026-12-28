use ruma::{RoomVersionId, event_id, room_id};
use serde_json::{from_value, json};

use super::{pending::redacted_event, *};

#[test]
fn redaction_keeps_the_targets_private_fields_alone() {
	let target = object(json!({
		"type": "m.room.message",
		"content": { "body": "hello", "msgtype": "m.text" },
		"unsigned": {
			"transaction_id": "target-txn",
			"org.matrix.msc4140.delay_id": "syd_target",
			"org.tuwunel.device_id": "TARGETDEV",
			"foreign.reference": "$redaction",
		},
	}));

	let reason = object(json!({
		"type": "m.room.redaction",
		"content": { "redacts": "$target" },
		"unsigned": { "transaction_id": "redactor-txn", "org.tuwunel.device_id": "REDACTORDEV" },
	}));

	let redacted = redact_keeping_thread(target, true, &rules(), redacted_because(reason))
		.expect("redactable event");

	let expected = object(json!({
		"transaction_id": "target-txn",
		"org.matrix.msc4140.delay_id": "syd_target",
		"org.tuwunel.device_id": "TARGETDEV",
		"redacted_because": {
			"type": "m.room.redaction",
			"content": { "redacts": "$target" },
		},
	}));

	assert_eq!(unsigned(&redacted), &expected);
}

#[test]
fn unredacted_content_is_not_an_already_redacted() {
	let target = object(json!({
		"type": "m.room.message",
		"content": { "body": "hello", "msgtype": "m.text" },
	}));

	let applied = already_redacted(target, &rules(), because()).expect("redactable event");

	assert!(applied.is_none());
}

#[test]
fn emptied_content_is_restored_alone_in_unsigned() {
	let target = object(json!({
		"type": "m.room.message",
		"content": {},
		"unsigned": { "foreign.reference": "$redaction" },
	}));

	let redacted = already_redacted(target, &rules(), because())
		.expect("redactable event")
		.expect("redaction already applied");

	let unsigned = unsigned(&redacted);

	assert_eq!(unsigned.len(), 1);
	assert!(unsigned.contains_key("redacted_because"));
}

#[test]
fn kept_content_is_an_already_redacted() {
	let target = object(json!({
		"type": "m.room.member",
		"state_key": "@alice:example.org",
		"content": { "membership": "join" },
	}));

	let applied = already_redacted(target, &rules(), because()).expect("redactable event");

	assert!(applied.is_some());
}

#[test]
fn restored_row_matches_a_native_redaction() {
	let original = object(json!({
		"type": "m.room.message",
		"room_id": "!room:example.org",
		"sender": "@alice:example.org",
		"content": { "body": "hello", "msgtype": "m.text" },
		"unsigned": { "transaction_id": "target-txn" },
	}));

	let imported = object(json!({
		"type": "m.room.message",
		"room_id": "!room:example.org",
		"sender": "@alice:example.org",
		"content": {},
		"unsigned": { "foreign.reference": "$redaction", "transaction_id": "target-txn" },
	}));

	let native =
		redact_keeping_thread(original, true, &rules(), because()).expect("redactable event");

	let restored = already_redacted(imported, &rules(), because())
		.expect("redactable event")
		.expect("redaction already applied");

	assert_eq!(restored, native);
}

#[test]
fn restored_root_keeps_its_thread_summary() {
	let relations =
		json!({ "m.thread": { "count": 2, "latest_event": { "event_id": "$reply" } } });

	let target = object(json!({
		"type": "m.room.message",
		"content": {},
		"unsigned": { "m.relations": relations },
	}));

	let redacted = already_redacted(target, &rules(), because())
		.expect("redactable event")
		.expect("redaction already applied");

	assert_eq!(
		unsigned(&redacted).get("m.relations"),
		Some(&CanonicalJsonValue::Object(object(relations)))
	);
}

#[test]
fn unredactable_or_foreign_room_rows_are_left_alone() {
	let room_id = room_id!("!room:example.org");
	let unrecorded = object(json!({ "room_id": room_id, "content": {} }));
	let create = object(json!({
		"type": "m.room.create",
		"room_id": room_id,
		"content": { "room_version": "11" },
	}));

	let elsewhere = object(json!({ "room_id": "!other:example.org", "content": {} }));

	assert!(restorable(&unrecorded, room_id));
	assert!(!restorable(&create, room_id));

	// An ACL that never had content reads as its own redacted form.
	let acl = object(json!({
		"type": "m.room.server_acl", "room_id": room_id, "content": {},
	}));

	assert!(redactable(&acl, room_id));
	assert!(!restorable(&acl, room_id));
	assert!(!redactable(&create, room_id));
	assert!(!restorable(&elsewhere, room_id));
}

#[test]
fn recorded_redaction_is_found() {
	let unrecorded = object(json!({ "content": {} }));
	let recorded = object(json!({
		"unsigned": { "redacted_because": { "event_id": "$redaction" } },
	}));

	let nameless = object(json!({ "unsigned": { "redacted_because": {} } }));

	assert!(recorded_redaction(&unrecorded).is_none());
	assert!(recorded_redaction(&recorded).is_some());
	assert!(recorded_redaction(&nameless).is_some());
}

#[test]
fn a_redaction_placed_redacted_keeps_its_target() {
	let target = event_id!("$target");
	let cases = [
		(
			RoomVersionId::V10,
			json!({ "redacts": target, "content": { "reason": "spam" } }),
		),
		(
			RoomVersionId::V11,
			json!({ "content": { "redacts": target, "reason": "spam" } }),
		),
	];

	for (version, fields) in cases {
		let rules = version.rules().expect("known room version");
		let base = object(json!({
			"type": "m.room.redaction",
			"room_id": "!room:example.org",
			"sender": "@moderator:example.org",
			"origin_server_ts": 1,
			"depth": 2,
			"prev_events": [],
			"auth_events": [],
			"hashes": { "sha256": "aaaa" },
		}));

		let json = base.into_iter().chain(object(fields)).collect();

		let id = event_id!("$redaction");
		let pdu = PduEvent::from_object_and_eventid(id, json).expect("redaction event");
		let json = pdu.to_canonical_object();
		let (redacted, stored) =
			redacted_event(&pdu, json, &rules.redaction, because()).expect("redactable event");

		assert!(redacted.is_redacted(), "{version}: the event is redacted");
		assert_eq!(
			redacted.redacts_id(&rules).as_deref(),
			Some(target),
			"{version}: and still names its target"
		);

		assert!(
			stored["content"]
				.as_object()
				.is_some_and(|content| !content.contains_key("reason")),
			"{version}: its stored content loses the reason"
		);
	}
}

fn object(value: serde_json::Value) -> CanonicalJsonObject {
	from_value(value).expect("canonical JSON object")
}

fn unsigned(pdu: &CanonicalJsonObject) -> &CanonicalJsonObject {
	pdu.get("unsigned")
		.and_then(CanonicalJsonValue::as_object)
		.expect("unsigned object")
}

fn rules() -> RedactionRules {
	RoomVersionId::V11
		.rules()
		.expect("known room version")
		.redaction
}

fn because() -> RedactedBecause {
	redacted_because(object(json!({
		"type": "m.room.redaction",
		"content": { "redacts": "$target" },
	})))
}
