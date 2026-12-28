use serde_json::{Value, from_value, json};
use tuwunel_core::utils::u64_from_u8;
use tuwunel_matrix::{Pdu, PduCount};

use super::{
	bundling::{is_editable, is_valid_edit},
	typed_relations::{CHILD_COUNT_OFFSET, KEY_LEN, PREFIX_LEN, Tag, key, prefix},
};

#[test]
fn typed_relation_key_round_trips() {
	let shortroomid = 0x0102_0304_0506_0708_u64;
	let parent = PduCount::Normal(0x1112_1314_1516_1718);
	let child_ts = 0x2122_2324_2526_2728_u64;
	let child = PduCount::Normal(0x3132_3334_3536_3738);

	let key = key(shortroomid, parent, Tag::Replace, child_ts, child);

	assert_eq!(key.len(), KEY_LEN);
	assert_eq!(&key[..8], &shortroomid.to_be_bytes());
	assert_eq!(&key[8..16], &parent.to_be_bytes());
	assert_eq!(key[16], u8::from(Tag::Replace));
	assert_eq!(&key[17..25], &child_ts.to_be_bytes());

	let read_child = PduCount::from_unsigned(u64_from_u8(&key[CHILD_COUNT_OFFSET..KEY_LEN]));

	assert_eq!(read_child, child);

	let prefix = prefix(shortroomid, parent, Tag::Replace);

	assert_eq!(prefix.len(), PREFIX_LEN);
	assert!(key.starts_with(&prefix));
}

#[test]
fn rel_tag_wire_bytes() {
	assert_eq!(u8::from(Tag::Replace), 0x01);
	assert_eq!(u8::from(Tag::Reference), 0x02);
}

/// Each rule of a valid edit decides alone, for the original and for the edit.
///
/// Every row changes the members it names on an otherwise valid pair.
#[test]
fn edit_validity_rules_decide_alone() {
	let redacted = json!({ "redacted_because": { "event_id": "$redaction:example.com" } });
	let relation = json!({ "rel_type": "m.replace", "event_id": "$other:example.com" });
	let thread = json!({ "rel_type": "m.thread", "event_id": "$other:example.com" });

	let originals = [
		("a message", json!({}), true),
		("a thread reply", json!({ "content": { "m.relates_to": thread } }), true),
		("an edit", json!({ "content": { "m.relates_to": relation } }), false),
		("a state event", json!({ "state_key": "" }), false),
		("a redacted event", json!({ "unsigned": redacted }), false),
	];

	for (case, changes, editable) in originals {
		assert_eq!(is_editable(&event_with(&changes)), editable, "an edit of {case}");
	}

	let encrypted = json!({ "type": "m.room.encrypted", "content": {} });
	let edits = [
		("a full edit", json!({}), true),
		("a redacted edit", json!({ "unsigned": redacted }), false),
		("a state event", json!({ "state_key": "" }), false),
		("another room", json!({ "room_id": "!other:example.com" }), false),
		("another sender", json!({ "sender": "@bob:example.com" }), false),
		("another type", json!({ "type": "m.sticker" }), false),
		("an encrypted edit of a plain event", encrypted.clone(), false),
		("no new content", json!({ "content": {} }), false),
		("null new content", json!({ "content": { "m.new_content": null } }), false),
		(
			"new content that is no object",
			json!({ "content": { "m.new_content": "edited" } }),
			false,
		),
		("content that is no object", json!({ "content": [{}] }), false),
	];

	for (case, changes, valid) in edits {
		let edit = event_with(&changes);

		assert_eq!(is_valid_edit(&event_with(&json!({})), &edit), valid, "{case}");
	}

	let encrypted = event_with(&encrypted);

	assert!(is_valid_edit(&encrypted, &encrypted), "an encrypted edit shows no new content");
}

fn event_with(changes: &Value) -> Pdu {
	let mut event = json!({
		"type": "m.room.message",
		"content": { "m.new_content": {} },
		"event_id": "$event:example.com",
		"room_id": "!room:example.com",
		"sender": "@alice:example.com",
		"prev_events": ["$prev:example.com"],
		"auth_events": ["$auth:example.com"],
		"origin_server_ts": 1_838_188_000,
		"depth": 12,
		"hashes": { "sha256": "thishashcoversallfieldsincasethisisredacted" },
	});

	changes
		.as_object()
		.into_iter()
		.flatten()
		.for_each(|(member, value)| event[member] = value.clone());

	from_value(event).expect("test fixture should deserialize as a valid PDU")
}
