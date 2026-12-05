use ruma::{
	CanonicalJsonObject, event_id, events::AnySyncMessageLikeEvent, room_id, serde::Raw, uint,
	user_id,
};
use serde_json::{from_value, json};
use tuwunel_core::utils::u64_from_u8;
use tuwunel_matrix::{
	Pdu,
	pdu::{PduCount, PduId, RawPduId},
};

use super::{may_root_thread, recording::may_root_in, summary::update_thread_bundle_raw};
use crate::test_utils::{pdu_json, with_state_key};

mod append;
mod redact;

#[test]
fn stored_and_decoded_events_agree_on_thread_root_eligibility() {
	let room = room_id!("!room:localhost");
	let thread = json!({ "rel_type": "m.thread", "event_id": "$root:localhost" });
	let reply = json!({ "m.in_reply_to": { "event_id": "$root:localhost" } });
	let contents = [
		json!({ "body": "plain" }),
		json!({ "body": "reply", "m.relates_to": reply }),
		json!({ "body": "threaded", "m.relates_to": thread }),
		json!({ "body": "null", "m.relates_to": null }),
		json!({ "body": "untyped", "m.relates_to": { "rel_type": null } }),
		json!({ "body": "custom", "m.relates_to": { "rel_type": 5 } }),
		json!({ "body": "string", "m.relates_to": "$root:localhost" }),
		json!({ "body": "array", "m.relates_to": [thread] }),
		json!("no object"),
		json!([null]),
	];

	let (event_id, sender) = (event_id!("$row:localhost"), user_id!("@a:localhost"));
	let rows = contents.iter().flat_map(|content| {
		let message = pdu_json(event_id, room, sender, "m.room.message", content);
		let state = with_state_key(message.clone(), "");

		[message, state]
	});

	for row in rows {
		let row: CanonicalJsonObject = from_value(row).expect("a canonical row");
		let (here, elsewhere) = (may_root_in(&row, room), may_root_in(&row, room_id!("!b:x")));
		let pdu = Pdu::from_object(row).expect("a decodable event");

		assert_eq!(here, may_root_thread(&pdu), "{pdu:?}");
		assert!(!elsewhere, "another room: {pdu:?}");
	}
}

#[test]
fn backfilled_activity_key_sorts_before_normal() {
	let shortroomid = 0x0102_0304_0506_0708_u64;

	let normal: RawPduId = PduId { shortroomid, count: PduCount::Normal(1) }.into();

	let backfilled: RawPduId = PduId {
		shortroomid,
		count: PduCount::Backfilled(-5),
	}
	.into();

	assert_eq!(normal.shortroomid(), backfilled.shortroomid());
	assert!(backfilled.as_bytes() < normal.as_bytes());
}

#[test]
fn latest_count_value_round_trips() {
	let counts = [
		PduCount::Normal(1),
		PduCount::Normal(0x1112_1314_1516_1718),
		PduCount::Backfilled(0),
		PduCount::Backfilled(-42),
	];

	for count in counts {
		let read = PduCount::from_unsigned(u64_from_u8(&count.to_be_bytes()));

		assert_eq!(read, count);
	}
}

#[test]
fn thread_bundle_update_preserves_valid_siblings() {
	let mut unsigned: CanonicalJsonObject = from_value(json!({
		"age": 4612,
		"m.relations": {
			"m.replace": { "event_id": "$edit:example.com" },
			"m.thread": {
				"count": 3,
				"current_user_participated": false,
				"latest_event": { "event_id": "$old:example.com" },
				"org.example.extra": true,
			},
		},
	}))
	.expect("test unsigned data should be canonical JSON");

	let latest_event: Raw<AnySyncMessageLikeEvent> = from_value(json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "latest" },
		"event_id": "$latest:example.com",
		"sender": "@alice:example.com",
		"origin_server_ts": 1,
	}))
	.expect("test latest event should be valid JSON");

	update_thread_bundle_raw(&mut unsigned, &latest_event, uint!(1));

	let unsigned =
		serde_json::to_value(unsigned).expect("updated unsigned data should be valid JSON");

	let thread = &unsigned["m.relations"]["m.thread"];

	assert_eq!(thread["count"], 4);
	assert_eq!(thread["current_user_participated"], false);
	assert_eq!(thread["latest_event"]["event_id"], "$latest:example.com");
	assert_eq!(thread["org.example.extra"], true);
	assert_eq!(unsigned["m.relations"]["m.replace"]["event_id"], "$edit:example.com");
	assert_eq!(unsigned["age"], 4612);
}

#[test]
fn thread_bundle_update_repairs_fields_without_clearing_siblings() {
	let mut unsigned: CanonicalJsonObject = from_value(json!({
		"m.relations": {
			"m.thread": {
				"count": "invalid",
				"current_user_participated": null,
				"latest_event": null,
				"org.example.extra": { "kept": true },
			},
		},
	}))
	.expect("test unsigned data should be canonical JSON");

	let latest_event: Raw<AnySyncMessageLikeEvent> = from_value(json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "latest" },
		"event_id": "$latest:example.com",
		"sender": "@alice:example.com",
		"origin_server_ts": 1,
	}))
	.expect("test latest event should be valid JSON");

	update_thread_bundle_raw(&mut unsigned, &latest_event, uint!(1));

	let unsigned =
		serde_json::to_value(unsigned).expect("updated unsigned data should be valid JSON");

	let thread = &unsigned["m.relations"]["m.thread"];

	assert_eq!(thread["count"], 1);
	assert_eq!(thread["current_user_participated"], true);
	assert_eq!(thread["latest_event"]["event_id"], "$latest:example.com");
	assert_eq!(thread["org.example.extra"], json!({ "kept": true }));
}
