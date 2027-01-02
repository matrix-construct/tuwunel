//! Tests that the walk names each fault a writer could leave in its stored rows.
//!
//! Each row of the table damages a writer-built history as one fault would and
//! names the kind the walk reports. Three faults leave no stored row to witness
//! them, so only the property test sees them: a lost side row of a one-version
//! group, such a group's anchor moved to another chain version, and an
//! after-state record cut to its before-state. Faults that leave the rows a
//! correct writer would leave have no row at all: a reseek, an empty
//! difference that mints a version, a dropped permit, a copy that does not
//! restate, a dropped tombstone, a skipped pointer read as none, and a dropped
//! anchor check.

use std::collections::BTreeSet;

use futures::TryStreamExt;
use ruma::{RoomId, room_id};
use tuwunel_core::{
	Result,
	itertools::Itertools,
	result::NotFound,
	utils::{TryReadyExt, u64_from_bytes},
};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::TypeStateKey;

use super::{
	Walked, config, continued_group, counts, current_key, found, index_key, main_key, side_key,
	store_events,
};
use crate::{
	Services,
	integrity::manifold::{
		events::EVENT_ROWS,
		rows::{CURRENT, INDEX, MAIN, POINTER, SIDE},
		versions::META,
	},
	rooms::{
		manifold::{
			key::encode_cell,
			meta::{Kind, Meta, encode_tail},
			tests::{
				oracle::{Index, Oracle},
				property::Workload,
			},
		},
		state::event_row::State,
	},
	test_utils::fixture,
};

struct Fault {
	name: &'static str,

	write: Write,

	/// `None` means no stored row shows the fault.
	kind: Option<&'static str>,
}

// A raw write: its map, its key, and its value, `None` removing the row.
type Write = (&'static str, Vec<u8>, Option<Vec<u8>>);

// An after-state record: its event, its before-state and its after-state.
type Record = (u64, u64, u64);

#[tokio::test]
async fn the_walk_names_each_fault_from_stored_rows() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let workload = Box::pin(Workload::new(services, room_id!("!m:x"), 31)).await;
	let workload = Box::pin(workload.run(150)).await;
	let oracle = workload.oracle();

	store_events(services, oracle);
	assert_eq!(counts(services).await, found([]), "a writer-built history holds no fault");

	let records = records(services).await?;

	for Fault { name, write, kind } in faults(services, oracle, &records)? {
		let saved = saved(services, &write).await?;

		written(services, write);

		assert_named(name, kind, &counts(services).await);
		written(services, saved);
		assert_eq!(
			counts(services).await,
			found([]),
			"{name}: restored, the history holds no fault"
		);
	}

	Ok(())
}

#[tokio::test]
async fn the_walk_passes_the_second_workload() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let workload = Box::pin(Workload::new(services, room_id!("!m:x"), 32)).await;
	let workload = Box::pin(workload.run(150)).await;

	store_events(services, workload.oracle());
	assert_eq!(
		counts(services).await,
		found([]),
		"a second writer-built history holds no fault"
	);

	Ok(())
}

async fn records(services: &Services) -> Result<Vec<Record>> {
	services.db[EVENT_ROWS]
		.raw_stream()
		.ready_try_filter_map(|(key, value)| {
			let recorded = u64_from_bytes(key)?;
			let State { before, after } = State::decode(value)?;

			Ok(after.map(|after| (recorded, before, after)))
		})
		.try_collect()
		.await
}

/// Builds the table's rows over a history and its after-state records.
///
/// Each row targets a version of the shape its fault needs, such as a sparse
/// chain version with a row setting a cell for a lost main row. A row whose
/// fault no stored row shows expects no finding.
fn faults(services: &Services, oracle: &Oracle, records: &[Record]) -> Result<Vec<Fault>> {
	let room_id = oracle.room_id();
	let sets_cell = |handle: u64| {
		oracle
			.rows(handle)
			.iter()
			.any(|(_, event)| event.is_some())
	};

	let sparse = oracle
		.handles()
		.find(|&handle| {
			chain(oracle, handle) && oracle.index(handle) == Index::Sparse && sets_cell(handle)
		})
		.expect("the history holds a sparse chain version setting a cell");

	let (cell, event) = oracle
		.rows(sparse)
		.iter()
		.find_map(|(cell, event)| Some((cell, (*event)?)))
		.expect("the sparse version sets a cell");

	let other = oracle
		.handles()
		.flat_map(|handle| oracle.rows(handle))
		.find_map(|(other, event)| event.filter(|_| other != cell))
		.expect("the history holds an event of another cell");

	let (side, side_cell, group) = side_row(oracle, cell);
	let (member, member_group, moved) = continuation(oracle);
	let (lone, lone_moved) = one_version_group(oracle, records);
	let (lone_cell, _) = &oracle.rows(lone)[0];
	let (group_first, group_side) = over_side(oracle);
	let newest = oracle
		.chain_at(u64::MAX)
		.expect("the history holds a chain version");

	let older = oracle
		.chain_at(newest.saturating_sub(1))
		.expect("the history holds two chain versions");

	let (recorded, before, lacking) = record_lacking(oracle, records);
	let (tailed, tail) = continued_group(oracle);

	let skipped = services
		.globals
		.pending_count()
		.end
		.saturating_add(100);

	let set = |map, key: &[u8], value: &[u8]| (map, key.to_vec(), Some(value.to_vec()));
	let unset = |map, key: &[u8]| (map, key.to_vec(), None);
	let meta = |handle: u64, room_id: &RoomId, kind: Kind| {
		set(META, &handle.to_be_bytes(), &Meta { room_id, kind }.encode())
	};

	let pointer = |handle: u64| set(POINTER, room_id.as_bytes(), &handle.to_be_bytes());
	let record =
		|after| set(EVENT_ROWS, &recorded.to_be_bytes(), &State { before, after }.encode());

	let main = main_key(room_id, cell, sparse)?;
	let lone_row = side_key(room_id, lone, lone_cell, lone)?;
	let side_row = side_key(room_id, group, side_cell, side)?;
	let index = index_key(room_id, sparse)?;
	let current = current_key(room_id)?;
	let tail_row = serialize_key((tailed, Interfix))?;
	let malformed_tail = [&tailed.to_be_bytes()[..], &[0x00]].concat();
	let member_kind = Kind::Side { group: member_group, anchor: moved };
	let lone_kind = Kind::Side { group: lone, anchor: lone_moved };
	let first_kind = Kind::Side { group: group_first, anchor: group_side };
	let above = meta(skipped, room_id, oracle.kind(lone));

	let faults = [
		("a lost main row", unset(MAIN, &main), Some("index-entry-without-row")),
		(
			"a main value naming another cell's event",
			set(MAIN, &main, &encode_cell(Some(other))),
			Some("misfiled-event"),
		),
		("a lost side row of a one-version group", unset(SIDE, &lone_row), None),
		(
			"a side value naming another cell's event",
			set(SIDE, &side_row, &encode_cell(Some(event))),
			Some("misfiled-event"),
		),
		(
			"a chain version's lost meta row",
			unset(META, &sparse.to_be_bytes()),
			Some("row-without-version"),
		),
		(
			"a chain version's meta row naming another room",
			meta(sparse, room_id!("!other:x"), Kind::Chain),
			Some("row-in-other-room"),
		),
		(
			"a continuation's anchor moved",
			meta(member, room_id, member_kind),
			Some("group-disagrees"),
		),
		("a one-version group's anchor moved", meta(lone, room_id, lone_kind), None),
		(
			"a group anchored on a side version",
			meta(group_first, room_id, first_kind),
			Some("anchor-not-chain"),
		),
		(
			"a pointer at an older chain version",
			pointer(older),
			Some("pointer-not-newest"),
		),
		(
			"an after-state record naming a version without its event",
			record(Some(lacking)),
			Some("record-mismatch"),
		),
		("a lost index row", unset(INDEX, &index), Some("rows-without-index")),
		("a lost tail row", unset(META, &tail_row), Some("tail-mismatch")),
		("a version without rows above its group's tail", above, Some("tail-mismatch")),
		("an after-state record cut to its before-state", record(None), None),
		(
			"a pointer past every drawn position",
			pointer(skipped),
			Some("pointer-not-newest"),
		),
		(
			"a lost current-state version",
			unset(CURRENT, &current),
			Some("current-not-pointer"),
		),
		(
			"a current state at an older chain version",
			set(CURRENT, &current, &older.to_be_bytes()),
			Some("current-not-pointer"),
		),
		(
			"a current-state version cut short",
			set(CURRENT, &current, &newest.to_be_bytes()[1..]),
			Some("undecodable-row"),
		),
		(
			"a tail key not ending in the separator",
			set(META, &malformed_tail, &encode_tail(tail)),
			Some("undecodable-row"),
		),
	];

	let faults = faults
		.into_iter()
		.map(|(name, write, kind)| Fault { name, write, kind })
		.collect_vec();

	Ok(faults)
}

/// Finds a side row setting a cell other than `cell`, to name another cell's
/// event.
///
/// It returns the row's version, its cell and its group.
fn side_row<'a>(oracle: &'a Oracle, cell: &TypeStateKey) -> (u64, &'a TypeStateKey, u64) {
	oracle
		.handles()
		.find_map(|handle| {
			let Kind::Side { group, .. } = oracle.kind(handle) else {
				return None;
			};

			let (side_cell, _) = oracle
				.rows(handle)
				.iter()
				.find(|(side_cell, event)| event.is_some() && side_cell != cell)?;

			Some((handle, side_cell, group))
		})
		.expect("the history holds a side version setting a cell")
}

/// Finds a later member of a group, to move its anchor.
///
/// It returns the member, its group, and a chain version below the group other
/// than its anchor.
fn continuation(oracle: &Oracle) -> (u64, u64, u64) {
	let (member, member_group, anchor) = oracle
		.handles()
		.find_map(|handle| match oracle.kind(handle) {
			| Kind::Side { group, anchor } if group != handle => Some((handle, group, anchor)),
			| _ => None,
		})
		.expect("the history continues a group");

	let moved = oracle
		.handles()
		.find(|&handle| chain(oracle, handle) && handle != anchor && handle < member_group)
		.expect("the history holds another chain version below the group");

	(member, member_group, moved)
}

/// Finds a one-version group whose version has stored rows and is absent from
/// every record, to damage unseen.
///
/// It returns the group and a chain version below it other than its anchor.
fn one_version_group(oracle: &Oracle, records: &[Record]) -> (u64, u64) {
	let named: BTreeSet<u64> = records
		.iter()
		.flat_map(|&(_, before, after)| [before, after])
		.collect();

	let eligible = |handle: u64| {
		!named.contains(&handle)
			&& !oracle.rows(handle).is_empty()
			&& oracle
				.tails()
				.all(|(continued, _)| continued != handle)
	};

	let (lone, lone_anchor) = oracle
		.handles()
		.filter(|&handle| eligible(handle))
		.find_map(|handle| match oracle.kind(handle) {
			| Kind::Side { group, anchor } if group == handle => Some((handle, anchor)),
			| _ => None,
		})
		.expect("the history holds a one-version group no record names");

	let lone_moved = oracle
		.handles()
		.find(|&handle| chain(oracle, handle) && handle != lone_anchor && handle < lone)
		.expect("the history holds another chain version below the one-version group");

	(lone, lone_moved)
}

/// Finds a group's first version above another side version, to anchor the
/// group on it.
///
/// It returns the group and the side version below it.
fn over_side(oracle: &Oracle) -> (u64, u64) {
	let side_below = |handle: u64| {
		oracle
			.handles()
			.find(|&below| below < handle && !chain(oracle, below))
	};

	oracle
		.handles()
		.find_map(|handle| match oracle.kind(handle) {
			| Kind::Side { group, .. } if group == handle =>
				side_below(handle).map(|below| (handle, below)),
			| _ => None,
		})
		.expect("the history holds a group above another side version")
}

/// Finds a record of a state row's event, to point at a version without it.
///
/// It returns the event, the record's before-state, and a version not holding
/// the event in its cell.
fn record_lacking(oracle: &Oracle, records: &[Record]) -> (u64, u64, u64) {
	records
		.iter()
		.find_map(|&(recorded, before, _)| {
			let ((kind, state_key), _) = oracle
				.handles()
				.flat_map(|handle| oracle.rows(handle))
				.find(|(_, event)| *event == Some(recorded))?;

			let kind = kind.to_cow_str();
			let lacking = oracle
				.handles()
				.find(|&handle| oracle.get(handle, &kind, state_key) != Some(recorded))?;

			Some((recorded, before, lacking))
		})
		.expect("the history records an after-state for a state row's event")
}

fn chain(oracle: &Oracle, handle: u64) -> bool { oracle.kind(handle) == Kind::Chain }

async fn saved(services: &Services, (map, key, _): &Write) -> Result<Write> {
	let value = services.db[*map].get(key).await.present()?;

	Ok((map, key.clone(), value.map(|value| value.to_vec())))
}

fn written(services: &Services, (map, key, value): Write) {
	match value {
		| Some(value) => services.db[map].insert(&key, &value),
		| None => services.db[map].remove(&key),
	}
}

fn assert_named(name: &str, kind: Option<&str>, walked: &Walked) {
	let Some(kind) = kind else {
		assert_eq!(walked, &found([]), "{name}: no stored row shows it");
		return;
	};

	let named = walked
		.as_ref()
		.is_ok_and(|counts| counts.get(kind).is_some_and(|&count| count > 0));

	assert!(named, "{name}: the walk names it {kind}, and found {walked:?}");
}
