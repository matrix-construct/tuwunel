use std::iter::once;

use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_matrix::TypeStateKey;

use super::{
	EVENT_IDS, OUTLIERS, Walked, config, counts, event_id, found, history, index_key,
	index_value, main_key, point, restore_meta, side_key, store_event, store_events,
};
use crate::{
	Services,
	integrity::manifold::{
		events::EVENT_ROWS,
		rows::{INDEX, MAIN, POINTER, SIDE},
		versions::META,
	},
	rooms::{
		manifold::{
			key::encode_cell,
			meta::{Kind, Meta},
			tests::{
				oracle::{Oracle, set},
				rows::store,
			},
		},
		state::event_row::{State, Value as StateValue},
	},
	test_utils::{failed_read, fixture},
};

// The cases' own events, above every event the oracle draws.
const ELSEWHERE: u64 = 100_001;
const UNSTORED: u64 = 100_002;
const MESSAGE: u64 = 100_003;
const PURGED: u64 = 100_004;

const PDU_IDS: &str = "eventid_pduid";

// A row naming an event: its version, its cell and the event.
type Named<'a> = (u64, &'a TypeStateKey, u64);

#[tokio::test]
async fn rows_name_events_of_their_cells() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = history(services, room_id!("!e:x"))?;
	let room_id = oracle.room_id();
	let named = named_events(&oracle).collect_vec();

	assert_eq!(
		counts(services).await,
		found([]),
		"a history whose rows name stored events of their own cells holds no fault",
	);

	let event_at_other_key = |cell: &TypeStateKey| {
		named
			.iter()
			.find(|(_, other, _)| other.0 == cell.0 && other.1 != cell.1)
			.map(|&(_, _, other)| other)
	};

	let (version, cell, event, other) = named
		.iter()
		.filter(|&&(version, ..)| oracle.kind(version) == Kind::Chain)
		.find_map(|&(version, cell, event)| {
			event_at_other_key(cell).map(|other| (version, cell, event, other))
		})
		.expect("the history holds events of one type under two state keys");

	let key = main_key(room_id, cell, version)?;

	services.db[MAIN].insert(&key, encode_cell(Some(other)));
	assert_eq!(
		counts(services).await,
		found([("misfiled-event", 1)]),
		"a chain row naming an event of its type under another state key is reported",
	);

	let other_type = named
		.iter()
		.find(|(_, named, _)| named.0 != cell.0 && named.1 == cell.1)
		.map(|&(_, _, other)| other)
		.expect("the history holds events of two types under one state key");

	services.db[MAIN].insert(&key, encode_cell(Some(other_type)));
	assert_eq!(
		counts(services).await,
		found([("misfiled-event", 1)]),
		"a chain row naming an event of its state key under another type is reported",
	);

	services.db[MAIN].insert(&key, encode_cell(Some(UNSTORED)));
	assert_eq!(
		counts(services).await,
		found([("missing-event", 1)]),
		"a chain row naming an unstored event is reported in a room with a pointer",
	);

	services.db[POINTER].remove(room_id.as_bytes());
	assert_eq!(
		counts(services).await,
		found([]),
		"a chain row naming an unstored event is not reported in a room with no pointer",
	);

	point(services, &oracle)?;
	services.db[MAIN].insert(&key, encode_cell(Some(event)));

	let (side, group, side_cell, side_event) = named
		.iter()
		.find_map(|&(version, cell, event)| match oracle.kind(version) {
			| Kind::Side { group, .. } => Some((version, group, cell, event)),
			| Kind::Chain => None,
		})
		.expect("the history holds a side row naming an event");

	let side_key = side_key(room_id, group, side_cell, side)?;
	let (kind, state_key) = side_cell;

	store_event(services, ELSEWHERE, room_id!("!other:x"), &kind.to_cow_str(), Some(state_key));
	services.db[SIDE].insert(&side_key, encode_cell(Some(ELSEWHERE)));
	assert_eq!(
		counts(services).await,
		found([("misfiled-event", 1)]),
		"a side row naming an event of its cell in another room is reported",
	);

	services.db[SIDE].insert(&side_key, encode_cell(Some(side_event)));

	let rows = named
		.iter()
		.filter(|&&(_, _, other)| other == event)
		.count();

	let rows = u64::try_from(rows)?;

	let (kind, state_key) = cell;
	let restore = || store_event(services, event, room_id, &kind.to_cow_str(), Some(state_key));

	services.db[EVENT_IDS].insert(&event.to_be_bytes(), [0xFF]);
	assert_eq!(
		counts(services).await,
		found([("unreadable-event", rows)]),
		"every row naming an event whose id does not decode is reported",
	);

	let stored_id = event_id(event);

	restore();
	services.db[OUTLIERS].insert(stored_id.as_bytes(), b"{}");
	assert_eq!(
		counts(services).await,
		found([("unreadable-event", rows)]),
		"every row naming an event whose stored copy does not decode is reported",
	);

	services.db[OUTLIERS].remove(stored_id.as_bytes());
	services.db[PDU_IDS].insert(stored_id.as_bytes(), [0x01; 3]);
	assert_eq!(
		counts(services).await,
		found([("malformed-mapping", rows)]),
		"every row naming an event whose timeline mapping does not decode is reported",
	);

	Ok(())
}

#[tokio::test]
async fn after_records_hold_their_events_change() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = history(services, room_id!("!e:x"))?;
	let room_id = oracle.room_id();
	let (before, version, cell, event) = replacement(&oracle);
	let older = older(&oracle, before, version, cell);
	let unused = oracle
		.handles()
		.last()
		.expect("the history holds a version")
		.saturating_add(1_000);

	let row = event.to_be_bytes();

	assert_record(
		services,
		event,
		(before, version),
		found([]),
		"a record of an event's change alone over its predecessor holds",
	)
	.await;

	services.db[EVENT_ROWS].insert(&[0x01; 7], record(before, version));
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"an event row whose key does not decode is reported",
	);

	services.db[EVENT_ROWS].remove(&[0x01; 7]);
	services.db[EVENT_ROWS].insert(&UNSTORED.to_be_bytes(), [0x01; 5]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"an event row whose value does not decode is reported",
	);

	services.db[EVENT_ROWS].remove(&UNSTORED.to_be_bytes());

	assert_record(
		services,
		event,
		(older, version),
		found([("record-mismatch", 1)]),
		"a record over an older version, another cell changed since, is reported",
	)
	.await;

	assert_record(
		services,
		event,
		(version, version),
		found([]),
		"a record of an event its cell already held names one version twice",
	)
	.await;

	assert_record(
		services,
		event,
		(before, before),
		found([("record-mismatch", 1)]),
		"a record whose after-state does not hold its event is reported",
	)
	.await;

	assert_record(
		services,
		event,
		(before, unused),
		found([("record-unresolved", 1)]),
		"a record naming a state with no version is reported",
	)
	.await;

	services.db[EVENT_ROWS].insert(&row, State { before, after: None }.encode());
	assert_eq!(counts(services).await, found([]), "a row recording no after-state is not read");

	store_event(services, MESSAGE, room_id, "m.room.message", None);
	assert_record(
		services,
		MESSAGE,
		(before, version),
		found([("record-mismatch", 1)]),
		"a record of an event with no state key over a changed cell is reported",
	)
	.await;

	assert_record(
		services,
		MESSAGE,
		(version, version),
		found([]),
		"a record of an event with no state key names one version twice",
	)
	.await;

	let (kind, state_key) = cell;

	store_event(services, PURGED, room_id, &kind.to_cow_str(), Some(state_key));
	services.db[OUTLIERS].remove(event_id(PURGED).as_bytes());
	services.db[EVENT_ROWS]
		.insert(&PURGED.to_be_bytes(), record(unused, unused.saturating_add(1)));

	assert_eq!(
		counts(services).await,
		found([]),
		"a record whose event's stored copy a purge removed is not read, its states unresolved",
	);

	let other_version = unused.saturating_add(2);
	let elsewhere = elsewhere(other_version);

	store(&services.manifold, &elsewhere)?;
	store_events(services, &elsewhere);
	assert_record(
		services,
		event,
		(other_version, version),
		found([("record-mismatch", 1)]),
		"a record whose before-state is a version of another room is reported, never read as a \
		 delta across rooms",
	)
	.await;

	Ok(())
}

/// Records an event's before-state and after-state, then asserts what the walk
/// finds.
///
/// The row stays, so the next case overwrites it.
async fn assert_record(
	services: &Services,
	event: u64,
	(before, after): (u64, u64),
	expected: Walked,
	claim: &str,
) {
	services.db[EVENT_ROWS].insert(&event.to_be_bytes(), record(before, after));

	assert_eq!(counts(services).await, expected, "{claim}");
}

/// A record a purge left names states older than any version its room has.
///
/// A room not joined again has none, and one joined again starts a new chain
/// above them.
#[tokio::test]
async fn a_purged_rooms_records_are_passed_over() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = history(services, room_id!("!e:x"))?;
	let oldest = oracle
		.handles()
		.next()
		.expect("the history holds a version");

	let [before, after] = [oldest.saturating_sub(2), oldest.saturating_sub(1)];

	for room_id in [room_id!("!gone:x"), oracle.room_id()] {
		store_event(services, PURGED, room_id, "m.room.name", Some(""));
		assert_record(
			services,
			PURGED,
			(before, after),
			found([]),
			&format!("a record naming states older than any version of {room_id} is passed over"),
		)
		.await;
	}

	for states in [(before, UNSTORED), (UNSTORED, after), (oldest, after)] {
		assert_record(
			services,
			PURGED,
			states,
			found([("record-unresolved", 1)]),
			"a record of a state the room should hold is reported",
		)
		.await;
	}

	Ok(())
}

#[tokio::test]
async fn records_are_skipped_where_their_rows_do_not_decode() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = history(services, room_id!("!e:x"))?;
	let room_id = oracle.room_id();
	let (before, version, cell, event) = replacement(&oracle);
	let older = older(&oracle, before, version, cell);
	let row = event.to_be_bytes();

	let meta = Meta { room_id, kind: Kind::Chain }.encode();
	let retagged: Vec<u8> = once(0x02)
		.chain(meta.into_iter().skip(1))
		.collect();

	services.db[EVENT_ROWS].insert(&row, record(before, version));
	services.db[META].insert(&version.to_be_bytes(), retagged);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a record whose version's meta row does not decode is skipped, the row reported once",
	);

	restore_meta(services, &oracle, version);

	let index = index_key(room_id, version)?;
	let over_long: Vec<u8> = index.iter().copied().chain([0x01]).collect();
	let cells = index_value(oracle.rows(version).iter().map(|(cell, _)| cell));

	services.db[INDEX].insert(&over_long, &cells);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a record in a room holding an index key that does not decode is skipped",
	);

	services.db[INDEX].remove(&over_long);

	let main = main_key(room_id, cell, version)?;

	services.db[MAIN].insert(&main, [0x01; 5]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a record in a room holding a chain value that does not decode is skipped",
	);

	let main_long: Vec<u8> = main.iter().copied().chain([0x01]).collect();

	services.db[MAIN].insert(&main, encode_cell(Some(event)));
	services.db[MAIN].insert(&main_long, encode_cell(Some(event)));
	services.db[EVENT_ROWS].insert(&row, record(older, version));
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a record in a room holding a chain key that does not decode is skipped",
	);

	services.db[MAIN].remove(&main_long);
	services.db[INDEX].insert(&index, [0x01]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a record in a room holding an index value that does not decode is skipped",
	);

	services.db[INDEX].insert(&index, &cells);
	services.db[MAIN].insert(room_id.as_bytes(), encode_cell(Some(event)));
	services.db[EVENT_ROWS].insert(&row, record(older, version));
	assert_eq!(
		counts(services).await,
		found([("record-mismatch", 1), ("undecodable-row", 1)]),
		"a chain key with no separator after its room lies outside the room's rows, whose \
		 records are still read",
	);

	services.db[MAIN].remove(room_id.as_bytes());
	services.db[EVENT_ROWS].insert(&row, record(before, version));
	services.manifold.meta_read.fail();
	assert_eq!(
		counts(services).await,
		Err(failed_read().to_string()),
		"a failed read of a record's version ends the walk",
	);

	Ok(())
}

fn named_events(oracle: &Oracle) -> impl Iterator<Item = Named<'_>> {
	oracle.handles().flat_map(move |version| {
		oracle
			.rows(version)
			.iter()
			.filter_map(move |(cell, event)| Some((version, cell, (*event)?)))
	})
}

/// Finds a chain version replacing one cell its predecessor held.
///
/// It returns the predecessor, the version, the cell and the version's event.
fn replacement(oracle: &Oracle) -> (u64, u64, &TypeStateKey, u64) {
	let single_cell_change = |version: u64| {
		let [(cell, Some(event))] = oracle.rows(version) else {
			return None;
		};

		let before = oracle.chain_at(version.checked_sub(1)?)?;
		let (kind, state_key) = cell;

		oracle
			.get(before, &kind.to_cow_str(), state_key)
			.map(|_| (before, version, cell, *event))
	};

	oracle
		.handles()
		.filter(|&handle| oracle.kind(handle) == Kind::Chain)
		.find_map(single_cell_change)
		.expect("the history holds a chain version replacing one cell its predecessor held")
}

/// Finds a chain version below `before` with another cell changed since, up
/// to `version`.
fn older(oracle: &Oracle, before: u64, version: u64, cell: &TypeStateKey) -> u64 {
	oracle
		.handles()
		.filter(|&handle| oracle.kind(handle) == Kind::Chain && handle < before)
		.find(|&older| {
			oracle
				.delta(older, version)
				.iter()
				.any(|(changed, _)| changed != cell)
		})
		.expect("the history holds an older chain version with another change since")
}

fn record(before: u64, after: u64) -> StateValue { State { before, after: Some(after) }.encode() }

fn elsewhere(position: u64) -> Oracle {
	let mut oracle = Oracle::new(room_id!("!other:x"));

	oracle.chain(position, &[set("m.room.name", "", ELSEWHERE)]);
	oracle
}
