//! The writer tests share these helpers.
//!
//! They write an oracle's versions through the manifold's row emitter and
//! check them through its reads.

use futures::{TryStreamExt, future::lazy};
use ruma::{RoomId, events::StateEventType};
use tuwunel_core::{
	Error, Result,
	itertools::Itertools,
	utils::{stream::TryReadyExt, u64_from_bytes},
};
use tuwunel_database::{Interfix, Txn, deserialize_key, serialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{
	oracle::{Edit, Oracle, STATE_KEYS, TYPES, cell},
	reads_match,
};
use crate::{
	Services,
	rooms::{
		manifold::{
			At, Change, Current, Put, Row, Service, Version, current_rows, key::CurrentKey,
			version_rows,
		},
		short::ShortStateHash,
	},
	test_utils::ExpectedRow,
};

const MAIN: &str = "roomcellposition_shorteventid";
const SIDE: &str = "roomgroupcellposition_shorteventid";
const INDEX: &str = "roomposition_changedcells";
const META: &str = "shortstatehash_statemeta";
const CURRENT: &str = "roomcell_shorteventid";

/// A room's current state as stored.
///
/// It is the handle its version row names, none without that row, and its cells in
/// the order of their keys.
pub(crate) type CurrentState = (Option<u64>, Vec<(TypeStateKey, ShortEventId)>);

/// Writes a version's rows in one write of its own.
///
/// The rows come from the writer's emitter, so a read of them checks it.
pub(crate) fn write_rows(services: &Services, room_id: &RoomId, at: At, changes: &[Change]) {
	let rows = version_rows(room_id, at, changes);

	services
		.manifold
		.stage_rows(services.db.txn(), rows)
		.execute();
}

/// Asserts every version an oracle holds resolves and reads as the oracle says.
///
/// Each handle's meta row resolves as the oracle places it, and every read of
/// it, of every type and of every cell the oracle can name, matches.
pub(crate) async fn assert_versions(manifold: &Service, oracle: &Oracle) -> Result {
	let room_id = oracle.room_id();

	for handle in oracle.handles() {
		let resolved = manifold.resolve(handle).await?;

		assert_eq!(resolved, Some(version(oracle, handle)), "{room_id}'s {handle} resolves");

		let cells = TYPES.into_iter().cartesian_product(STATE_KEYS);

		reads_match(manifold, oracle, handle, cells).await?;
	}

	Ok(())
}

/// Returns the version an oracle expects a handle to resolve to.
///
/// The oracle derives it from its own history, not from the stored meta row.
pub(crate) fn version(oracle: &Oracle, handle: u64) -> Version {
	Version {
		room_id: oracle.room_id().to_owned(),
		at: oracle.at(handle),
	}
}

/// Returns the version at a room's chain position, whether or not one is stored.
///
/// A read of a position between two versions is the older one's state.
pub(crate) fn chain_version(room_id: &RoomId, position: u64) -> Version {
	Version {
		room_id: room_id.to_owned(),
		at: At::Chain(position),
	}
}

/// Points a room's state at a handle, under its state lock.
///
/// The pointer is written alone, whatever rows the handle names.
pub(crate) async fn point(services: &Services, room_id: &RoomId, handle: u64) {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.set_room_state(room_id, handle, &state_lock);
}

/// Lists the rows a version writes, with their maps' names, for a batch probe.
///
/// The rows come from the writer's own emitter, so a probe expects exactly what
/// a stage of the version writes.
pub(crate) fn expected_rows(room_id: &RoomId, at: At, changes: &[Change]) -> Vec<ExpectedRow> {
	version_rows(room_id, at, changes)
		.map(expected)
		.collect()
}

/// Lists the rows a version writes to its room's current state, for a batch probe.
///
/// A cell the version leaves absent is a row the write deletes.
pub(crate) fn expected_current(
	room_id: &RoomId,
	version: u64,
	changes: &[Change],
) -> Vec<ExpectedRow> {
	let cells = changes.iter().map(|(cell, event)| (cell, *event));

	current_rows(room_id, version, cells)
		.map(|current| match current {
			| Current::Cell(Row { key, value }) | Current::Version(Row { key, value }) =>
				(CURRENT, key, Some(value.to_vec())),
			| Current::Removed(key) => (CURRENT, key, None),
		})
		.collect()
}

/// Reads a room's current state as stored.
///
/// The scan is the test's own, so a check of the writes does not rest on the
/// manifold's reads.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn current_rows_of(
	services: &Services,
	room_id: &RoomId,
) -> Result<CurrentState> {
	let prefix = serialize_key((room_id, Interfix))?;
	let rows: Vec<_> = services.db[CURRENT]
		.raw_stream_prefix(&prefix)
		.ready_and_then(|(key, value)| {
			let named = key
				.ne(&*prefix)
				.then(|| deserialize_key(key))
				.transpose()?
				.map(|(_, kind, state_key): CurrentKey<'_>| cell(kind, state_key));

			Ok((named, u64_from_bytes(value)?))
		})
		.try_collect()
		.await?;

	let version = rows
		.iter()
		.find(|(named, _)| named.is_none())
		.map(|&(_, version)| version);

	let cells = rows
		.into_iter()
		.filter_map(|(named, event)| named.map(|cell| (cell, event)))
		.collect();

	Ok((version, cells))
}

/// Sets one cell of a room's state in a write of its own, and returns the
/// room's state after it.
///
/// The write takes the room's state lock, as an event's does.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn commit_cell(
	services: &Services,
	room_id: &RoomId,
	kind: &str,
	state_key: &str,
	event: ShortEventId,
) -> Result<ShortStateHash> {
	let manifold = &services.manifold;
	let state_lock = services.state.mutex.lock(room_id).await;
	let prepared = manifold
		.prepare_cell(room_id, &StateEventType::from(kind), state_key, event)
		.await?;

	let (txn, state, count) = manifold
		.stage_prepared(services.db.txn(), room_id, prepared, &state_lock)
		.await?;

	txn.execute();
	drop(count);

	Ok(state)
}

/// Draws a position from the global counter for a version a test writes
/// itself.
///
/// A fixture's counter starts low and rows written directly do not move it, so
/// a later stage would otherwise draw positions below the test's versions.
pub(crate) fn position(services: &Services) -> u64 { *services.globals.next_count() }

/// Commits a write on its first poll.
///
/// The probe helpers arm their watchers before they poll the write, so its
/// commit notifies them.
pub(crate) fn executed(txn: Txn) -> impl Future<Output = Result> {
	lazy(|_| {
		txn.execute();

		Ok(())
	})
}

/// Reads one cell at a stored handle.
///
/// An absent cell reads as `None`; a handle with no meta row panics, and a
/// failed read is an error.
pub(crate) async fn get(
	manifold: &Service,
	handle: u64,
	kind: &str,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let version = resolved(manifold, handle).await?;

	manifold
		.version_get(&version, &StateEventType::from(kind), state_key)
		.await
}

/// Resolves a stored handle, which must have a meta row.
///
/// A failed read is an error; a handle with no meta row panics, since the test
/// wrote the version it names.
pub(crate) async fn resolved(manifold: &Service, handle: u64) -> Result<Version> {
	let version = manifold.resolve(handle).await?;

	Ok(version.expect("the handle has a meta row"))
}

pub(crate) fn chain_of(mut oracle: Oracle, position: u64, edits: &[Edit]) -> Oracle {
	oracle.chain(position, edits);
	oracle
}

pub(crate) fn side_of(mut oracle: Oracle, position: u64, parent: u64, edits: &[Edit]) -> Oracle {
	oracle.side(position, parent, edits);
	oracle
}

pub(crate) fn is_inconsistent(error: &Error) -> bool {
	matches!(error, Error::InconsistentRoomState(..))
}

fn expected(put: Put) -> ExpectedRow {
	match put {
		| Put::Main(Row { key, value }) => (MAIN, key, Some(value.to_vec())),
		| Put::Side(Row { key, value }) => (SIDE, key, Some(value.to_vec())),
		| Put::Index(Row { key, value }) => (INDEX, key, Some(value.to_vec())),
		| Put::Meta(Row { key, value }) => (META, key, Some(value.to_vec())),
		| Put::Tail(Row { key, value }) => (META, key, Some(value.to_vec())),
	}
}
