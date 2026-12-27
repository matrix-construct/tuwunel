//! Tests that the previous content and sender a migrated database left off its
//! state events are restored once.
//!
//! No service test can create the foreign column, so the origin's stamp in
//! `global` stands in for it.

use futures::future::try_join_all;
use ruma::{EventId, RoomId, UserId, event_id, room_id};
use serde_json::{Value, json, to_value};
use tuwunel_core::Result;
use tuwunel_database::Json;

use super::config;
use crate::{
	Services,
	migrations::{
		fresh, marker_present, markers::remove as remove_marker, migrate, prev_content::MARKER,
	},
	test_utils::{alice, bob, fixture, pdu_id, pdu_json, with_field, with_state_key},
};

type Snapshot = Vec<(u64, Vec<u8>)>;

#[tokio::test]
async fn lost_previous_state_is_restored_once() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	fresh(services).await?;
	assert!(marker_present(services, MARKER).await?);

	remove_marker(&services.db, MARKER)?;
	services.db["global"].insert("unembed_unsigned_info", []);
	seed(services);

	let seeded = snapshot(services, &[1, 3, 4, 5, 6, 7, 8]).await?;

	migrate(services, false).await?;

	let restored = services
		.timeline
		.get_pdu_json_from_id(&pdu_id(2))
		.await?;

	let unsigned = restored
		.get("unsigned")
		.map(to_value)
		.transpose()?;

	let expected = json!({
		"replaces_state": "$topic1:localhost",
		"prev_content": { "topic": "one" },
		"prev_sender": alice(),
	});

	assert!(marker_present(services, MARKER).await?);
	assert_eq!(unsigned, Some(expected));

	// The walk's probe selects neither row, so the method is called directly.
	let state_lock = services.state.mutex.lock(room()).await;

	for event_id in [event_id!("$topic3:localhost"), event_id!("$msg:localhost")] {
		let restored = services
			.timeline
			.restore_prev_content(event_id, &state_lock)
			.await?;

		assert!(!restored, "{event_id} was rewritten");
	}

	// The walk counts this error as a failed row.
	let unreadable = services
		.timeline
		.restore_prev_content(event_id!("$topic5:localhost"), &state_lock)
		.await;

	assert!(unreadable.is_err(), "a restore without the previous content succeeded");

	assert_unchanged(services, &seeded).await
}

#[tokio::test]
async fn native_database_keeps_its_rows() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	fresh(services).await?;
	remove_marker(&services.db, MARKER)?;
	seed(services);

	let seeded = snapshot(services, &[1, 2, 3, 4, 5, 6, 7, 8]).await?;

	migrate(services, false).await?;

	assert!(marker_present(services, MARKER).await?);
	assert_unchanged(services, &seeded).await
}

/// Stores the eight rows the tests read, one at each count from 1.
///
/// Count 1 is the replaced topic, 2 the lost shape, 3 a row keeping a different
/// pair, 4 a type mismatch, 5 a missing replaced event and 6 a message naming a
/// replaced event. Count 7 is a topic with non-object content, and count 8
/// replaces it.
fn seed(services: &Services) {
	let (topic1, topic2) = (event_id!("$topic1:localhost"), event_id!("$topic2:localhost"));
	let (gone, missing) = (event_id!("$gone:localhost"), event_id!("$missing:localhost"));
	let (topic4, topic5) = (event_id!("$topic4:localhost"), event_id!("$topic5:localhost"));
	let (msg, body) = (event_id!("$msg:localhost"), json!({ "body": "hi", "msgtype": "m.text" }));
	let stale = json!({
		"replaces_state": topic2,
		"prev_content": { "topic": "stale" },
		"prev_sender": alice(),
	});

	let name = state(event_id!("$name:localhost"), bob(), "m.room.name", &json!({ "name": "n" }));
	let message = pdu_json(msg, room(), bob(), "m.room.message", &body);
	let rows = [
		topic(topic1, alice(), "one"),
		lost(topic(topic2, bob(), "two"), topic1),
		with_field(topic(event_id!("$topic3:localhost"), alice(), "three"), "unsigned", stale),
		lost(name, topic1),
		lost(topic(gone, bob(), "gone"), missing),
		lost(message, topic1),
		state(topic4, alice(), "m.room.topic", &json!("text")),
		lost(topic(topic5, bob(), "five"), topic4),
	];

	(1..)
		.zip(rows)
		.for_each(|(count, pdu)| store(services, count, &pdu));
}

fn store(services: &Services, count: u64, pdu: &Value) {
	let pdu_id = pdu_id(count);
	let event_id = pdu["event_id"].as_str().expect("event id");

	services.db["eventid_pduid"].insert(event_id.as_bytes(), pdu_id.as_bytes());
	services.db["pduid_pdu"].raw_put(pdu_id, Json(pdu));
}

async fn snapshot(services: &Services, counts: &[u64]) -> Result<Snapshot> {
	let row = async |count| {
		let row = services.db["pduid_pdu"]
			.get(&pdu_id(count))
			.await?;

		Ok((count, row.to_vec()))
	};

	try_join_all(counts.iter().copied().map(row)).await
}

async fn assert_unchanged(services: &Services, snapshot: &[(u64, Vec<u8>)]) -> Result {
	for (count, bytes) in snapshot {
		let row = services.db["pduid_pdu"]
			.get(&pdu_id(*count))
			.await?;

		assert_eq!(*row, **bytes, "row {count} was rewritten");
	}

	Ok(())
}

fn topic(event_id: &EventId, sender: &UserId, topic: &str) -> Value {
	state(event_id, sender, "m.room.topic", &json!({ "topic": topic }))
}

fn state(event_id: &EventId, sender: &UserId, kind: &str, content: &Value) -> Value {
	with_state_key(pdu_json(event_id, room(), sender, kind, content), "")
}

fn lost(pdu: Value, replaced: &EventId) -> Value {
	with_field(pdu, "unsigned", json!({ "replaces_state": replaced }))
}

fn room() -> &'static RoomId { room_id!("!prev:localhost") }
