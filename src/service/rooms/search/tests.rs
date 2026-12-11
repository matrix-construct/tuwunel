use std::borrow::Cow;

use futures::StreamExt;
use ruma::{CanonicalJsonObject, events::TimelineEventType, room_id};
use serde_json::{from_value, json, value::to_raw_value};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::SEP;
use tuwunel_matrix::pdu::{PduCount, PduId, RawPduId};

use super::{WORD_MAX_LEN, indexed_text, make_tokenid, stored_indexed_text, tokenize};
use crate::test_utils::{fixture, pdu_id};

#[test]
fn lowercase_expansion_preserves_the_full_search_key() {
	let body = "İ".repeat(25);
	let word = tokenize(&body).next().expect("one accepted word");
	let pdu_id = pdu_id(42);
	let key = make_tokenid(1, &word, &pdu_id);
	let expected: Vec<_> = 1_u64
		.to_be_bytes()
		.into_iter()
		.chain("i\u{307}".repeat(25).bytes())
		.chain([SEP])
		.chain(pdu_id.as_bytes().iter().copied())
		.collect();

	assert_eq!(body.len(), WORD_MAX_LEN);
	assert!(word.len() > WORD_MAX_LEN);
	assert_eq!(key.as_slice(), expected);
	assert!(key.spilled());
}

#[test]
fn a_message_is_indexed_by_its_body_and_a_topic_by_its_plain_text() {
	let text = |kind: TimelineEventType, content| {
		let content = to_raw_value(&content).expect("the content serializes");

		indexed_text(&kind, &content).map(Cow::into_owned)
	};

	let body = json!({"msgtype": "m.text", "body": "Hello there"});
	let topic = json!({"topic": "legacy", "m.topic": {"m.text": [
		{"mimetype": "text/html", "body": "<b>rich</b>"},
		{"mimetype": "text/plain", "body": "plain"},
	]}});

	assert_eq!(
		text(TimelineEventType::RoomMessage, body.clone()).as_deref(),
		Some("Hello there")
	);

	assert_eq!(text(TimelineEventType::RoomTopic, topic).as_deref(), Some("plain"));
	assert_eq!(
		text(TimelineEventType::RoomTopic, json!({"topic": "legacy"})).as_deref(),
		Some("legacy"),
	);

	assert_eq!(text(TimelineEventType::RoomName, body), None, "other kinds have none");
	assert_eq!(text(TimelineEventType::RoomMessage, json!({"body": 7})), None);
	assert_eq!(text(TimelineEventType::RoomMessage, json!({})), None, "nor a redacted one");
}

#[test]
fn stored_and_decoded_text_agree_for_every_content_shape() {
	let rich = json!({"topic": "legacy", "m.topic": {"m.text": [
		{"mimetype": "text/html", "body": "<b>rich</b>"},
		{"body": "plain"},
	]}});

	let cases = [
		("m.room.message", json!({"msgtype": "m.text", "body": "Hello there"})),
		("m.room.message", json!({"body": "An \"escaped\" body"})),
		("m.room.message", json!(["Array words"])),
		("m.room.message", json!([])),
		("m.room.message", json!({"body": null})),
		("m.room.message", json!({"body": 7})),
		("m.room.message", json!({"body": ""})),
		("m.room.message", json!({})),
		("m.room.message", json!("A bare string")),
		("m.room.topic", json!({"topic": "legacy"})),
		("m.room.topic", rich),
		("m.room.topic", json!(["legacy"])),
		("m.room.name", json!({"name": "Not indexed", "body": "Nor this"})),
	];

	for (kind, content) in cases {
		let raw = to_raw_value(&content).expect("the content serializes");
		let decoded = indexed_text(&TimelineEventType::from(kind), &raw);
		let event: CanonicalJsonObject = from_value(json!({"type": kind, "content": content}))
			.expect("the event is canonical JSON");

		let stored = stored_indexed_text(&event);

		assert_eq!(stored, decoded, "{kind} with {content}");
	}

	let event = json!({"type": "m.room.message", "content": ["Array words"]});
	let event: CanonicalJsonObject = from_value(event).expect("the event is canonical JSON");

	assert_eq!(
		stored_indexed_text(&event).as_deref(),
		Some("Array words"),
		"an array content is decoded, not passed over"
	);
}

#[tokio::test]
async fn lowercase_expansion_remains_searchable() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!search:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let pdu: RawPduId = PduId { shortroomid, count: PduCount::Normal(42) }.into();

	let body = "İ".repeat(25);
	let word = tokenize(&body).next().expect("one accepted word");
	let mut txn = services.db.txn();

	services.search.stage_index(&mut txn, &pdu, &body);

	txn.execute();

	let found: Vec<_> = services
		.search
		.search_pdu_ids_query_words(shortroomid, &word)
		.collect()
		.await;

	assert_eq!(found, [pdu]);

	let mut txn = services.db.txn();

	services
		.search
		.stage_deindex(&mut txn, &pdu, &body);

	txn.execute();

	assert_eq!(services.db["tokenids"].count().await, 0, "the deindex removes every row");

	Ok(())
}
