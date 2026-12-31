//! Seeds, damages and counts room state in the store the live writers use.

#[cfg(test)]
mod tests;

use std::{iter::once, sync::Arc};

use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{EventId, OwnedEventId, RoomId, event_id, events::StateEventType};
use serde_json::json;
use tuwunel_core::{
	Error, Result, at,
	result::NotFound,
	utils::{IterStream, stream::TryReadyExt},
};
use tuwunel_database::{Interfix, keyval::KeyBuf, serialize_key};
use tuwunel_matrix::{TypeStateKey, room::state::resolution::StateMap};

use super::{ExpectedRow, alice, set_room_state, store_state_event};
use crate::{
	Service as _, Services,
	migrations::manifold::legacy::encode::snapshot as encode_snapshot,
	rooms::{
		manifold::{
			Prepared, Staged,
			meta::{Key as MetaKey, Meta},
		},
		short::ShortStateHash,
		state_accessor::Route,
		state_compressor::{CompressedState, parse_compressed_state_event},
	},
};

/// A store a room's state is kept in.
///
/// A writer refuses a room whose current state is in the other store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Store {
	/// Whole states compressed as snapshots, each a delta over another.
	Legacy,

	/// Versions of a room's state, each holding the cells it changed.
	Manifold,
}

/// The store the live writers use.
///
/// A room that a test writes to after seeding it has its state here.
pub(crate) const LIVE_STORE: Store = Store::Manifold;

// Far above any count a test store reaches, so no version takes it.
const UNPLACED: ShortStateHash = 1 << 39;

const META: &str = "shortstatehash_statemeta";

const PREFIXED: [&str; 3] = [
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
];

const CONTENTS: [&str; 6] = [
	"statehash_shortstatehash",
	"shortstatehash_statediff",
	"shortstatehash_statemeta",
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
];

/// Saves a full state as the room's current state and records it as the state
/// before an event.
///
/// A test that records several states saves each in turn, and the room's own
/// current state last.
pub(crate) async fn save_event_state(
	services: &Services,
	event_id: &EventId,
	room_id: &RoomId,
	state: Arc<CompressedState>,
) -> Result<ShortStateHash> {
	let shortstatehash = save_room_state(services, room_id, state).await?;
	let shorteventid = services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	services
		.state
		.put_event_state((shorteventid, shortstatehash));

	Ok(shortstatehash)
}

/// Saves a full state and makes it the room's current state, in the live
/// writers' store.
///
/// The state is stored before the room's pointer moves to it, or with it, and
/// its short state hash comes back.
pub(crate) async fn save_room_state(
	services: &Services,
	room_id: &RoomId,
	state: Arc<CompressedState>,
) -> Result<ShortStateHash> {
	save_room_state_in(services, LIVE_STORE, room_id, state).await
}

/// Stores a state of a room as a legacy snapshot alone, and returns its handle.
///
/// The handle has no version. The state holds a create event and Alice's join,
/// both stored, so a read that still looked in the legacy store would answer from
/// it.
pub(crate) async fn store_unplaced_state(
	services: &Services,
	room_id: &RoomId,
) -> Result<ShortStateHash> {
	let sender = alice();
	let store = async |event_id, cell, content| {
		store_state_event(services, room_id, event_id, sender, cell, &content).await
	};

	let created = (&StateEventType::RoomCreate, "");
	let create =
		store(event_id!("$unplaced_create"), created, json!({ "room_version": "11" })).await?;

	let joined = (&StateEventType::RoomMember, sender.as_str());
	let join =
		store(event_id!("$unplaced_join"), joined, json!({ "membership": "join" })).await?;

	let entries = [create, join]
		.map(parse_compressed_state_event)
		.into();

	encode_snapshot(&services.db, UNPLACED, None, &entries);

	Ok(UNPLACED)
}

/// Damages a state in the store that holds it, for a checked read to report.
///
/// A snapshot's delta is cut short, which a live read would panic on, and a
/// version loses the row its handle is resolved by.
pub(crate) async fn damage_state(services: &Services, shortstatehash: ShortStateHash) -> Result {
	let route = services
		.state_accessor
		.route(shortstatehash)
		.await?;

	let key = shortstatehash.to_be_bytes();

	match route {
		| Route::Legacy(_) => services.db["shortstatehash_statediff"].insert(&key, [0; 4]),
		| Route::Manifold(_) => services.db["shortstatehash_statemeta"].remove(&key),
	}

	services.state_compressor.clear_cache().await;

	Ok(())
}

/// Reports whether a read gave one item, the failure [`missed`] reports.
///
/// An empty read or one more item is no such answer.
pub(crate) fn missed_once<T>(items: &[Result<T>]) -> bool {
	matches!(items, [item] if missed(item))
}

/// Reports whether a read failed because its state handle has no version.
///
/// A not-found error never counts, whatever it says: a lost state must not read
/// as one that lacks a cell.
pub(crate) fn missed<T>(read: &Result<T>) -> bool {
	matches!(read, Err(Error::Database(message)) if message.contains("Missing state IDs"))
}

/// Reads a whole state.
///
/// A handle without a version fails the read, as does an entry that cannot be
/// read, which is never left out.
pub(crate) async fn full_state(
	services: &Services,
	shortstatehash: ShortStateHash,
) -> Result<StateMap<OwnedEventId>> {
	services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.map_ok(StateMap::from_iter)
		.await
}

/// Reads a whole state and sets `cells` in it.
///
/// Existing cells take the event IDs given for them.
pub(crate) async fn state_with<Cells>(
	services: &Services,
	shortstatehash: ShortStateHash,
	cells: Cells,
) -> Result<StateMap<OwnedEventId>>
where
	Cells: IntoIterator<Item = (TypeStateKey, OwnedEventId)>,
{
	full_state(services, shortstatehash)
		.map_ok(|state| with_cells(state, cells))
		.await
}

fn with_cells<Cells>(mut state: StateMap<OwnedEventId>, cells: Cells) -> StateMap<OwnedEventId>
where
	Cells: IntoIterator<Item = (TypeStateKey, OwnedEventId)>,
{
	state.extend(cells);
	state
}

/// The map that gains a row for each new state, in the live writers' store.
///
/// The row's key is the state's handle.
pub(crate) const fn handle_map() -> &'static str {
	match LIVE_STORE {
		| Store::Legacy => "shortstatehash_statediff",
		| Store::Manifold => "shortstatehash_statemeta",
	}
}

/// Counts the rows of each map that holds state contents, in both stores.
///
/// A state stored with nothing naming it still adds a row, so counts unchanged
/// show that none was stored.
pub(crate) async fn state_row_counts(services: &Services) -> Vec<usize> {
	CONTENTS
		.iter()
		.stream()
		.then(|map| services.db[*map].raw_keys().count())
		.collect()
		.await
}

/// Lists the manifold rows of a room, each by its map, its key and its value.
///
/// They are every row under the room's prefix, the meta row of each version and
/// the tail row of each group whose first version is there.
pub(crate) async fn manifold_rows(
	services: &Services,
	room_id: &RoomId,
) -> Result<Vec<ExpectedRow>> {
	let prefix = serialize_key((room_id, Interfix))?;
	let prefixed = PREFIXED.iter().stream().flat_map(|&map| {
		services.db[map]
			.raw_stream_prefix(&prefix)
			.map_ok(move |(key, value)| (map, KeyBuf::from_slice(key), Some(value.to_vec())))
	});

	let metas = handles(services, room_id)
		.map_ok(|handle| {
			[serialize_key(handle), serialize_key((handle, Interfix))]
				.into_iter()
				.stream()
		})
		.try_flatten()
		.ready_try_filter_map(|key| {
			let row = services.db[META]
				.get_blocking(&key)
				.present()?
				.map(|value| (META, key, Some(value.to_vec())));

			Ok(row)
		});

	prefixed.chain(metas).try_collect().await
}

/// Lists the versions of a room's state, oldest first.
///
/// Every meta row is read, so a version that no other row of the room names is
/// listed too.
pub(crate) async fn versions(
	services: &Services,
	room_id: &RoomId,
) -> Result<Vec<ShortStateHash>> {
	handles(services, room_id).try_collect().await
}

fn handles(
	services: &Services,
	room_id: &RoomId,
) -> impl Stream<Item = Result<ShortStateHash>> + Send {
	services.db[META]
		.raw_stream()
		.ready_try_filter_map(move |(key, value)| {
			let MetaKey::Version(handle) = MetaKey::decode(key)? else {
				return Ok(None);
			};

			let own = (Meta::decode(value)?.room_id == room_id).then_some(handle);

			Ok(own)
		})
}

async fn save_room_state_in(
	services: &Services,
	store: Store,
	room_id: &RoomId,
	state: Arc<CompressedState>,
) -> Result<ShortStateHash> {
	match store {
		| Store::Legacy => save_legacy_room_state(services, room_id, state).await,
		| Store::Manifold => save_manifold_room_state(services, room_id, &state).await,
	}
}

/// Saves a full state as a snapshot and makes it the room's current state.
///
/// For a test of the snapshots themselves, whatever store the live writers use.
pub(crate) async fn save_legacy_room_state(
	services: &Services,
	room_id: &RoomId,
	state: Arc<CompressedState>,
) -> Result<ShortStateHash> {
	let shortstatehash = services
		.state_compressor
		.save_state(room_id, state)
		.await?
		.shortstatehash;

	set_room_state(services, room_id, shortstatehash).await;

	Ok(shortstatehash)
}

/// Saves a full state as the next version of the room's chain.
///
/// The version and the room's pointer are one write. A state equal to the
/// room's current one gets no version, and the current handle comes back.
async fn save_manifold_room_state(
	services: &Services,
	room_id: &RoomId,
	state: &CompressedState,
) -> Result<ShortStateHash> {
	let entries = || {
		state
			.iter()
			.copied()
			.map(parse_compressed_state_event)
	};

	let keys: Vec<_> = services
		.short
		.multi_get_statekey_from_short(entries().map(at!(0)).stream())
		.try_collect()
		.await?;

	let state_lock = services.state.mutex.lock(room_id).await;
	let Prepared { tail, version } = services
		.manifold
		.prepare_full(room_id, keys.iter().zip(entries().map(at!(1))))
		.await?;

	let Some(version) = version else {
		return Ok(tail.expect("a room without state always gets a version"));
	};

	let (txn, Staged { handles, count }) = services
		.manifold
		.stage_chain(services.db.txn(), room_id, once(version), &state_lock)
		.await?;

	txn.execute();
	drop(count);

	Ok(handles[0])
}
