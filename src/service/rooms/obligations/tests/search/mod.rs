//! Search indexing waits for its event's count to retire.
//!
//! The runner reads the event's row under its lock and indexes the words it
//! finds there; a redaction or a purge removes them (`redaction`).

mod redaction;

use std::sync::atomic::Ordering;

use futures::TryStreamExt;
use ruma::{RoomId, room_id, user_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::SEP;
use tuwunel_matrix::pdu::RawPduId;

use super::{
	super::{
		Effect,
		federation::Recipients,
		key::{encode, tag},
		runner::Record,
	},
	Exit, normal, seed_event, store_pdu,
	worker::{crash_at, event_at, outstanding, ran, retired, with_worker},
};
use crate::{
	Services,
	test_utils::{fixture, invite, pdu_json, phased_fixture, send},
};

/// One index row's key.
type IndexKey = Vec<u8>;

/// A short id no room the server creates in a test reaches.
const SEEDED: u64 = 1 << 40;

#[tokio::test]
async fn a_record_indexes_its_message_and_its_topic() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!search:localhost");
	let message = normal(SEEDED, retired(services));
	let topic = normal(SEEDED, retired(services));
	let content = json!({"topic": "Plain topic"});

	seed_message(services, room, message)?;
	seed_kind(services, room, topic, "m.room.topic", &content)?;
	seed_search(services, topic);

	let runs = with_worker(services, ran(services, 2)).await;

	assert_eq!(runs, [message, topic], "each record runs once");
	assert_eq!(
		tokens(services).await?,
		[token(message, "obligated"), token(topic, "plain"), token(topic, "topic")],
		"each event's words are indexed"
	);

	assert!(outstanding(services).await?.is_empty(), "and its record is gone");

	Ok(())
}

#[tokio::test]
async fn a_record_with_nothing_to_index_goes_unparked() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!search:localhost");
	let contents =
		[json!({}), json!({"msgtype": "m.text"}), json!({"msgtype": "m.text", "body": 7})];

	for content in &contents {
		let id = normal(SEEDED, retired(services));

		seed_kind(services, room, id, "m.room.message", content)?;
		seed_search(services, id);
	}

	let runs = with_worker(services, ran(services, contents.len())).await;

	assert_eq!(runs.len(), contents.len(), "a redacted, a bodiless and a malformed message run");
	assert!(tokens(services).await?.is_empty(), "with nothing to index");
	assert!(outstanding(services).await?.is_empty(), "their records are gone");
	assert_eq!(*services.obligations.hooks.parks.borrow(), 0, "and none parked");

	Ok(())
}

#[tokio::test]
async fn a_crash_before_the_run_leaves_the_index_to_the_restart() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		let id = normal(SEEDED, retired(services));

		seed_message(services, room_id!("!search:localhost"), id)?;

		return crash_at(services, Exit::Before).await;
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record outlives a crash before its commit");
	assert!(tokens(services).await?.is_empty(), "with nothing indexed");

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, records, "the restart runs it");
	assert_eq!(tokens(services).await?, [token(records[0], "obligated")], "and indexes it");

	Ok(())
}

#[tokio::test]
async fn a_sent_message_is_indexed_once_its_count_retires() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let creator = user_id!("@creator:localhost");

	invite(services, room, creator, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let sent = send(services, room, creator, words(), &state_lock).await?;
	let id = services.timeline.get_pdu_id(&sent).await?;

	assert_eq!(outstanding(services).await?, [id], "the send stages its record");
	assert!(tokens(services).await?.is_empty(), "and indexes nothing itself");

	with_worker(services, ran(services, 1)).await;

	assert_eq!(tokens(services).await?, indexed(id), "the runner indexes it");
	assert_eq!(early(services), 0, "woken once the send's count retired");

	Ok(())
}

#[tokio::test]
async fn a_send_failing_after_its_commit_is_indexed_without_a_restart() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!sent:localhost");
	let creator = user_id!("@creator:localhost");
	let scanned = normal(SEEDED, retired(services));
	let thread = json!({"rel_type": "m.thread", "event_id": "$missing:localhost"});
	let reply = json!({"msgtype": "m.text", "body": "Searchable words", "m.relates_to": thread});

	invite(services, room, creator, user_id!("@member:localhost")).await?;
	seed_message(services, room_id!("!other:localhost"), scanned)?;

	let state_lock = services.state.mutex.lock(room).await;
	let runs = with_worker(services, async {
		// The startup scan is done once the other room's record has run, so
		// only the send's hint can find the reply's record.
		ran(services, 1).await;

		send(services, room, creator, reply, &state_lock)
			.await
			.expect_err("the reply's thread root is missing");

		ran(services, 2).await
	})
	.await;

	let tokens = tokens(services).await?;

	assert_eq!(runs[0], scanned, "the scan runs the other record first");
	assert!(
		indexed(runs[1])
			.iter()
			.all(|row| tokens.contains(row)),
		"the stored reply is indexed, woken by its hint alone"
	);

	assert_eq!(early(services), 0, "once its count retired");

	Ok(())
}

#[tokio::test]
async fn a_runs_words_and_its_records_delete_share_one_batch() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = normal(SEEDED, retired(services));

	seed_message(services, room_id!("!search:localhost"), id)?;

	let pdu = services.timeline.get_pdu_from_id(&id).await?;
	let key = encode(&id, tag::SEARCH);
	let record = Record {
		records: &services.db["roomeffectpdu_obligation"],
		pdu_id: &id,
		key: &key,
	};

	let (txn, _) =
		services
			.obligations
			.transition(Effect::Search, &pdu, Recipients::new(), record);

	let keys: Vec<_> = txn
		.keys()
		.map(|(map, key)| (map.name().to_owned(), key.to_vec()))
		.collect();

	assert!(
		keys.contains(&("tokenids".to_owned(), token(id, "obligated"))),
		"the run's words"
	);

	assert!(
		keys.contains(&("roomeffectpdu_obligation".to_owned(), key.to_vec())),
		"and its record's delete"
	);

	Ok(())
}

fn seed_message(services: &Services, room: &RoomId, id: RawPduId) -> Result {
	seed_event(services, room, &event_at(id), id)?;
	seed_search(services, id);

	Ok(())
}

fn seed_search(services: &Services, id: RawPduId) {
	services.db["roomeffectpdu_obligation"].insert(&encode(&id, tag::SEARCH), b"");
}

fn seed_kind(
	services: &Services,
	room: &RoomId,
	id: RawPduId,
	kind: &str,
	content: &JsonValue,
) -> Result {
	let event = event_at(id);
	let pdu = pdu_json(&event, room, user_id!("@sender:localhost"), kind, content);

	store_pdu(services, room, &event, id, &pdu)
}

fn words() -> JsonValue { json!({"msgtype": "m.text", "body": "Searchable words"}) }

fn indexed(id: RawPduId) -> [IndexKey; 2] { [token(id, "searchable"), token(id, "words")] }

fn token(id: RawPduId, word: &str) -> IndexKey {
	id.shortroomid()
		.into_iter()
		.chain(word.bytes())
		.chain([SEP])
		.chain(id.as_bytes().iter().copied())
		.collect()
}

/// Returns all search index keys in key order.
///
/// A test compares them with an expected list sorted by room, then word, then
/// event.
async fn tokens(services: &Services) -> Result<Vec<IndexKey>> {
	services.db["tokenids"]
		.raw_keys()
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await
}

/// Counts hints sent before their records' counts retired.
///
/// Such a hint can reach the runner while its record still waits on the
/// count, and nothing hints the record again until a restart.
fn early(services: &Services) -> usize {
	services
		.obligations
		.hooks
		.early
		.load(Ordering::Relaxed)
}
