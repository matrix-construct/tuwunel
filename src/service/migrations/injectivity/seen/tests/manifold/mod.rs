//! Tests what the repair reads of a database whose state has migrated: the event
//! aliases its cells name, and the event family without the state keys.
//!
//! Its state names no short state key, so a repair that still judged that family,
//! or the snapshots the migration left behind, would report rows nothing uses.

use futures::TryStreamExt;
use ruma::{RoomId, room_id};
use serde_json::{json, to_vec};
use tuwunel_core::Result;
use tuwunel_database::Database;

use super::{
	super::cleanup, CACHE_CLEARED, EVENTS, MARKER, Outcome, STATEKEYS, SUPERSEDED, Sample,
	Status, assert_absent, fix, interrupted, recorded, relation_key, remove_marker, sample,
	sampled, seed_aliases, seed_identity, settled, stamp_marker, words,
};
use crate::{
	Services,
	integrity::short_ids::{
		Reason, Shape,
		check::{Finding, cell_scan, check, scan},
		identity::{
			Family, Identities, Kind, census, census_events, consistent, events_consistent,
		},
		references::References,
	},
	migrations::manifold::MARKER as STATE_MARKER,
	rooms::manifold::{At, Change, tests::writer::write_rows},
	test_utils::{fixture, text, without_admin_room as config},
};

// The handle `seed_snapshot` writes.
const SNAPSHOT: u64 = 899;

// The short room id of a purged room, and the position its one event kept.
const PURGED: [u64; 2] = [60_001, 30];

#[tokio::test]
async fn cell_census_finds_aliases_in_the_state_maps() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = room_id!("!r:localhost");
	let side = At::Side { group: 12, position: 12, anchor: 10 };

	// A cell names each of the first two, a relation the third, and nothing the fourth.
	seed_aliases(db, EVENTS, 1..=4, event_id);
	seed_aliases(db, STATEKEYS, 5..=5, statekey);
	write_rows(services, room_id, At::Chain(10), &[change("a", Some(1))]);
	write_rows(services, room_id, side, &[change("b", Some(2))]);
	write_rows(services, room_id, At::Chain(11), &[change("a", None)]);
	db["relatesto_typed"].insert(&relation_key(), 3_u64.to_be_bytes());

	let identities = census(services).await?;
	let cells = References::cell_census(services, &identities).await?;

	assert_eq!(cells.events, [1, 2, 3].into(), "both state maps and the relation are read");
	assert!(cells.event_complete, "an absent cell is no damage");
	assert!(cells.statekeys.is_empty(), "no cell names a state key");
	assert!(!cells.statekey_complete, "so none can clear a state key alias");

	let legacy = References::census(services, &identities).await?;

	assert_eq!(legacy.events, [3].into(), "no snapshot names what the cells name");

	db["roomcellposition_shorteventid"].insert(b"damaged", [1_u8; 5]);

	let damaged = References::cell_census(services, &identities).await?;

	assert!(!damaged.event_complete, "a value of five bytes may name any event");

	Ok(())
}

fn event_id(short: u64) -> String { format!("$cell{short}:example.org") }

fn statekey(short: u64) -> Vec<u8> {
	[b"m.room.member\xff".as_slice(), format!("@{short}:example.org").as_bytes()].concat()
}

fn change(state_key: &str, event: Option<u64>) -> Change {
	(("m.room.member".into(), state_key.into()), event)
}

/// The cleanup after the cell census opens no column of the state keys.
///
/// A later release drops those columns. The family names one here that no
/// database holds, so an attempt to open it fails.
#[tokio::test]
async fn the_cell_census_keeps_the_state_key_columns_closed() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let identities = census_events(services).await?;
	let cells = References::cell_census(services, &identities).await?;
	let Identities { statekeys, .. } = identities;
	let dropped = over(statekeys, "no_such_column");
	let changed = cleanup(services, &dropped, &cells.statekeys, cells.statekey_complete).await;

	assert_eq!(text(changed), Ok(false), "the cleanup opened a state key column");

	Ok(())
}

fn over(mut family: Family, reverse: &'static str) -> Family {
	family.reverse = reverse;
	family
}

#[tokio::test]
async fn a_stop_request_interrupts_the_cell_census() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!r:localhost");

	seed_aliases(&services.db, EVENTS, 1..=1, event_id);
	write_rows(services, room_id, At::Chain(10), &[change("a", Some(1))]);

	let identities = census_events(services).await?;

	services.server.shutdown()?;

	assert!(
		interrupted(References::cell_census(services, &identities).await),
		"the walk of the cells honors a stop request"
	);

	Ok(())
}

#[tokio::test]
async fn the_event_family_settles_alone() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let events = &services.db["shorteventid_eventid"];
	let statekeys = &services.db["shortstatekey_statekey"];
	let short = 202_u64.to_be_bytes();

	assert!(consistent(services).await?, "a fresh database agrees");
	assert!(events_consistent(services).await?, "and so does its event family");

	statekeys.insert(&short, b"m.room.topic\xff");

	assert!(!consistent(services).await?, "a state key disagreement fails both families");
	assert!(events_consistent(services).await?, "but not the event family alone");

	statekeys.remove(&short);
	events.insert(&short, b"$reverse:example.org");

	assert!(!consistent(services).await?, "an event disagreement fails both families");
	assert!(!events_consistent(services).await?, "and the event family alone");

	Ok(())
}

#[tokio::test]
async fn the_event_census_reads_no_state_keys() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	seed_aliases(db, EVENTS, 1..=2, event_id);
	seed_aliases(db, STATEKEYS, 5..=5, statekey);
	db["statekey_shortstatekey"].insert(b"invalid", b"malformed");

	let both = census(services).await?;
	let alone = census_events(services).await?;

	assert_eq!(
		aliases(&both.statekeys),
		[(5, 105)],
		"the full census finds the state key alias"
	);

	assert!(both.statekeys.malformed > 0, "and the malformed state key row");
	assert!(alone.statekeys.candidates.is_empty(), "the event census finds neither");
	assert_eq!(alone.statekeys.malformed, 0, "nor counts the row");

	for (census, events) in [("full", &both.events), ("event", &alone.events)] {
		assert_eq!(
			aliases(events),
			[(1, 101), (2, 102)],
			"the {census} census finds the event aliases"
		);
	}

	Ok(())
}

// Each alias's short id, with the short id its event or state key kept.
fn aliases(family: &Family) -> Vec<(u64, u64)> {
	family
		.candidates
		.iter()
		.filter_map(|candidate| match candidate.kind {
			| Kind::Alias(winner) => Some((candidate.short, winner)),
			| _ => None,
		})
		.collect()
}

#[tokio::test]
async fn the_cell_scan_reports_events_and_rooms_only() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	seed_snapshot(db);
	seed_aliases(db, EVENTS, 301..=301, event_id);
	seed_aliases(db, STATEKEYS, 501..=501, statekey);
	db["pduid_pdu"].insert(&words(&[77, 5]), b"{}");
	db["roomid_shortroomid"].insert(b"!unreadable:example.org", [1, 2, 3]);

	let legacy: Vec<Finding> = scan(services).try_collect().await?;

	for shape in [Shape::StatekeyAlias, Shape::UnreachableState] {
		let reported = legacy
			.iter()
			.any(|finding| finding.shape == shape);

		assert!(reported, "the legacy scan reports {shape:?}");
	}

	let cells: Vec<Sample> = cell_scan(services)
		.map_ok(|finding| sampled(&finding))
		.try_collect()
		.await?;

	let expected = [
		sample(Shape::EventAlias, event_id(301).as_bytes(), Reason::Identity),
		sample(Shape::PurgeResidue, &77_u64.to_be_bytes(), Reason::Ownership),
		sample(Shape::PurgeResidue, &[], Reason::Ownership),
	];

	assert_eq!(
		cells, expected,
		"the event alias, the stray room id, then the room census left unproven"
	);

	Ok(())
}

// A legacy snapshot nothing refers to, of one cell whose short ids are sound.
fn seed_snapshot(db: &Database) {
	seed_identity(db, EVENTS, event_id(121).as_bytes(), 121);
	seed_identity(db, STATEKEYS, &statekey(221), 221);
	db["shortstatehash_statediff"].insert(&SNAPSHOT.to_be_bytes(), words(&[0, 221, 121]));
}

#[tokio::test]
async fn a_migrated_store_repairs_event_aliases_from_cells() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = room_id!("!r:localhost");
	let [alias, unnamed, unnamed_too, state_alias, unpaired] =
		[1_u64, 2, 3, 4, 106].map(u64::to_be_bytes);

	let kept = [
		("shorteventid_eventid", alias, "the alias a cell names"),
		(
			"shortstatehash_statediff",
			SNAPSHOT.to_be_bytes(),
			"a snapshot, though nothing names it",
		),
		("shortstatekey_statekey", state_alias, "a state key alias"),
	];

	seed_residue(services, room_id)?;
	db["roomid_version"].insert(room_id, b"11");
	stamp_marker(db, STATE_MARKER).await?;
	fix(services).await?;

	for (map, key, row) in kept {
		assert!(db[map].get(&key).await.is_ok(), "the repair keeps {row}");
	}

	for short in [unnamed, unnamed_too] {
		assert_absent(db, "shorteventid_eventid", &short, "an alias no cell names is reclaimed")
			.await;
	}

	assert_absent(db, "shortstatekey_statekey", &unpaired, "no state key row is healed").await;
	assert_absent(db, "pduid_pdu", &words(&PURGED), "a purged room's rows are cleared").await;
	assert_absent(db, "eventid_pduid", "$purged:localhost", "and its index of them").await;
	assert_absent(db, "roomid_version", room_id.as_bytes(), "a stored version is cleared").await;

	let outcome = recorded(db)
		.await?
		.expect("the repair records its outcome");

	assert_eq!(outcome.status, Status::Unfinished, "the kept alias is residue");
	assert_eq!(
		outcome.samples.as_slice(),
		[sample(Shape::EventAlias, event_id(1).as_bytes(), Reason::Identity)],
		"and the only residue the repair judges"
	);

	assert_eq!(outcome.counts.into_iter().sum::<u64>(), 1, "nothing else is counted");

	Ok(())
}

/// Seeds damage in every family the repair knows, of which a migrated database
/// judges the event aliases and the purged room alone.
///
/// A cell of the room names the first of three event aliases. The rest is a
/// state key alias, a state key without its reverse row, a legacy snapshot
/// nothing refers to, and what a purge left of another room.
fn seed_residue(services: &Services, room_id: &RoomId) -> Result {
	let db = &services.db;
	let purged = json!({
		"event_id": "$purged:localhost", "room_id": "!purged:localhost",
		"sender": "@local:localhost", "type": "m.room.message",
		"content": {"msgtype": "m.text", "body": "purged"},
		"origin_server_ts": 1, "depth": 1, "prev_events": [], "auth_events": [],
		"hashes": {"sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"},
	});

	seed_aliases(db, EVENTS, 1..=3, event_id);
	write_rows(services, room_id, At::Chain(10), &[change("a", Some(1))]);

	seed_aliases(db, STATEKEYS, 4..=4, statekey);
	db["statekey_shortstatekey"].insert(&statekey(6), 106_u64.to_be_bytes());

	seed_snapshot(db);

	db["pduid_pdu"].insert(&words(&PURGED), to_vec(&purged)?);
	db["eventid_pduid"].insert("$purged:localhost", words(&PURGED));

	Ok(())
}

#[tokio::test]
async fn a_migrated_store_settles_on_its_event_family() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let unpaired = 202_u64.to_be_bytes();

	db["shortstatekey_statekey"].insert(&unpaired, b"m.room.topic\xff");
	for marker in [SUPERSEDED, CACHE_CLEARED, STATE_MARKER] {
		stamp_marker(db, marker).await?;
	}

	fix(services).await?;
	assert_eq!(recorded(db).await?, Some(settled()), "the event family alone settles it");

	for marker in [MARKER, STATE_MARKER] {
		remove_marker(db, marker)?;
	}

	fix(services).await?;
	assert_eq!(
		recorded(db).await?,
		Some(Outcome::clean()),
		"before the migration a state key without its pair is repaired"
	);

	Ok(())
}

#[tokio::test]
async fn the_short_ids_check_reads_cells_after_the_migration() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_residue(services, room_id!("!r:localhost"))?;
	stamp_marker(&services.db, STATE_MARKER).await?;

	assert_eq!(
		shapes(services).await?,
		[Shape::EventAlias, Shape::EventAlias, Shape::EventAlias, Shape::PurgeResidue],
		"a migrated database is judged by its event ids and its rooms"
	);

	remove_marker(&services.db, STATE_MARKER)?;

	let legacy = shapes(services).await?;

	for shape in [Shape::StatekeyAlias, Shape::DanglingWinner, Shape::UnreachableState] {
		assert!(legacy.contains(&shape), "before its state migrates the check reports {shape:?}");
	}

	Ok(())
}

async fn shapes(services: &Services) -> Result<Vec<Shape>> {
	check(services)
		.map_ok(|finding| finding.shape)
		.try_collect()
		.await
}
