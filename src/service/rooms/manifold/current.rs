//! A room's current state: a row per present cell, and a version row naming the
//! chain version those cells are.
//!
//! A live write changes them with the room's pointer, and the startup migration
//! fills them ahead of it. The version row sorts before every cell, so one scan
//! reads both.

#[cfg(test)]
mod tests;

use futures::{
	Stream, StreamExt, TryFutureExt,
	future::Either::{Left, Right},
};
use ruma::{RoomId, events::StateEventType};
use tuwunel_core::{
	Err, Result, at, implement,
	utils::{result::NotFound, stream::TryReadyExt, u64_from_bytes},
};
use tuwunel_database::{Interfix, KeyBuf, KeyVal, SEP, Txn, deserialize_key};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use super::{
	At, Current, Service, Version,
	key::{CurrentKey, CurrentVersionKey, TypePrefix, key_buf},
	write::{inserted, removed},
};
use crate::rooms::short::ShortStateHash;

type Cell<Key = TypeStateKey> = (Key, ShortEventId);

// What a read finds of a room's current state: nothing without a version row.
type Found<Current> = Result<Option<Current>>;

// The room, the event type and the state key.
const CELL_FIELDS: usize = 3;

/// Stages rows of a room's current state, in the order given.
///
/// A later row under one key replaces an earlier, so the rows of two versions
/// leave the last one's state.
#[implement(Service)]
pub fn stage_currents<Rows>(&self, txn: Txn, rows: Rows) -> Txn
where
	Rows: IntoIterator<Item = Current>,
{
	rows.into_iter()
		.fold(txn, |txn, current| self.stage_current(txn, current))
}

/// Stages one row of a room's current state, or its delete.
///
/// Returns the caller's write with the row added, for more rows or its commit.
#[implement(Service)]
pub fn stage_current(&self, txn: Txn, current: Current) -> Txn {
	let map = &self.db.roomcell_shorteventid;

	match current {
		| Current::Cell(row) | Current::Version(row) => inserted(txn, map, row),
		| Current::Removed(key) => removed(txn, map, key),
	}
}

/// Stages the delete of a room's version row, without which its cells are no
/// current state.
///
/// The cells themselves stay until the room's rows are cleared.
#[implement(Service)]
pub fn stage_current_unset(&self, txn: Txn, room_id: &RoomId) -> Txn {
	removed(txn, &self.db.roomcell_shorteventid, version_key(room_id))
}

/// Stages the delete of every row of a room's current state.
///
/// Returns the caller's write and how many rows there were. The room's prefix
/// finds a row even when its key does not decode.
///
/// # Errors
///
/// A failed read. The write passed in is dropped.
#[implement(Service)]
pub(super) async fn stage_current_clear(
	&self,
	txn: Txn,
	room_id: &RoomId,
) -> Result<(Txn, usize)> {
	let map = &self.db.roomcell_shorteventid;
	let prefix = version_key(room_id);

	map.raw_keys_prefix(&prefix)
		.ready_try_fold((txn, 0_usize), |(txn, deleted), key| {
			Ok((removed(txn, map, key), deleted.saturating_add(1)))
		})
		.await
}

/// Streams a version's full state from the room's current state when they are
/// the same, else from the version's own rows.
///
/// Current state orders a state key before its extensions and a version's rows
/// order it after them, so a caller must not depend on the order. A version row
/// that does not decode is the stream's one error: reading the version's own rows
/// instead would hide the damage.
#[implement(Service)]
pub fn version_full_current<'a>(
	&'a self,
	version: &Version,
) -> impl Stream<Item = Result<Cell>> + Send + use<'a> {
	let version = version.clone();

	async move {
		let current = self.current_at(&version).await?;
		let cells = current
			.map(Left)
			.unwrap_or_else(|| Right(self.version_full(&version)));

		Ok(cells)
	}
	.try_flatten_stream()
}

/// Reads the room's current state when it is a version's own.
///
/// `None` for a side version, and when the room's version row is missing or names
/// another version.
#[implement(Service)]
async fn current_at<'a>(
	&'a self,
	version: &Version,
) -> Found<impl Stream<Item = Result<Cell>> + Send + use<'a>> {
	let At::Chain(position) = version.at else {
		return Ok(None);
	};

	self.current_full(&version.room_id)
		.map_ok(|current| {
			current
				.filter(|(held, _)| held.eq(&position))
				.map(at!(1))
		})
		.await
}

/// Reads a room's current state in one scan: the version it is, then its cells.
///
/// `None` when the room has no version row. That row sorts before every cell and
/// is taken from the scan that yields them, so the version and the cells are
/// always of one state. A cell that does not decode is an error item, and the
/// stream goes on.
///
/// # Errors
///
/// A version row that does not decode, or a failed read of the first row.
#[implement(Service)]
pub async fn current_full<'a>(
	&'a self,
	room_id: &RoomId,
) -> Found<(ShortStateHash, impl Stream<Item = Result<Cell>> + Send + use<'a>)> {
	let prefix = version_key(room_id);
	let version_len = prefix.len();
	let rows = Box::pin(self.current_scan(prefix)); // Unpin for into_future
	let (first, rows) = rows.into_future().await;
	let version = first
		.transpose()?
		.filter(|(key, _)| key.len().eq(&version_len))
		.map(|(_, value)| u64_from_bytes(value))
		.transpose()?;

	#[cfg(test)]
	self.current_park.park().await;

	let current = version.map(|version| (version, rows.ready_and_then(cell)));

	Ok(current)
}

/// Reads one type's cells in a room's current state, by state key.
///
/// `None` when the room has no version row, which is read apart from the cells. A
/// cell that does not decode is an error item, and the stream goes on.
///
/// # Errors
///
/// A version row that does not decode, or a failed read of it.
#[implement(Service)]
pub async fn current_type<'a>(
	&'a self,
	room_id: &RoomId,
	event_type: &StateEventType,
) -> Found<impl Stream<Item = Result<Cell<StateKey>>> + Send + use<'a>> {
	self.current_version(room_id)
		.map_ok(|version| version.map(|_| self.type_cells(room_id, event_type)))
		.await
}

/// Reads which version a room's current state is.
///
/// `None` when the room has no version row, whatever cells it has.
///
/// # Errors
///
/// A version row that does not decode, or a failed read.
#[implement(Service)]
pub async fn current_version(&self, room_id: &RoomId) -> Result<Option<ShortStateHash>> {
	self.current_value(&version_key(room_id)).await
}

#[implement(Service)]
fn type_cells<'a>(
	&'a self,
	room_id: &RoomId,
	event_type: &StateEventType,
) -> impl Stream<Item = Result<Cell<StateKey>>> + Send + use<'a> {
	let event_type = event_type.to_cow_str();
	let prefix = key_buf::<TypePrefix<'_>>((room_id, &event_type, Interfix));

	self.current_scan(prefix)
		.ready_and_then(state_key)
}

/// Streams the rows under a prefix, which the stream owns.
///
/// Each row borrows the cursor until the next one is read, so a caller decodes it
/// in place.
#[implement(Service)]
fn current_scan(&self, prefix: KeyBuf) -> impl Stream<Item = Result<KeyVal<'_>>> + Send {
	self.db
		.roomcell_shorteventid
		.raw_stream_from(&prefix)
		.ready_try_take_while(move |(key, _)| Ok(key.starts_with(&prefix)))
}

/// Reads one cell of a room's current state.
///
/// An absent cell is `None`. The version row is not read, so the answer does not
/// say whether the room has current state at all; [`Self::current_version`] does.
///
/// # Errors
///
/// A value that is not one event, or a failed read.
#[implement(Service)]
pub async fn current_get(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let event_type = event_type.to_cow_str();
	let key = key_buf::<CurrentKey<'_>>((room_id, &event_type, state_key));

	self.current_value(&key).await
}

#[implement(Service)]
async fn current_value(&self, key: &KeyBuf) -> Result<Option<u64>> {
	self.db
		.roomcell_shorteventid
		.get(key)
		.await
		.present()?
		.as_deref()
		.map(u64_from_bytes)
		.transpose()
}

fn cell((key, value): KeyVal<'_>) -> Result<Cell> {
	let (_, event_type, state_key) = cell_key(key)?;

	Ok(((event_type.into(), state_key.into()), u64_from_bytes(value)?))
}

fn state_key((key, value): KeyVal<'_>) -> Result<Cell<StateKey>> {
	let (_, _, state_key) = cell_key(key)?;

	Ok((state_key.into(), u64_from_bytes(value)?))
}

/// Decodes a cell's key, whose fields are counted first.
///
/// The codec reads a missing state key as an empty one, so it would take the
/// version row's key for a cell's, and it allows a trailing separator.
fn cell_key(key: &[u8]) -> Result<CurrentKey<'_>> {
	let fields = key.split(|byte| *byte == SEP).count();

	if fields != CELL_FIELDS {
		return Err!(Database("A current state row is not keyed by a type and a state key."));
	}

	deserialize_key(key)
}

// Every cell's key starts with it, so it is also the prefix of a scan.
fn version_key(room_id: &RoomId) -> KeyBuf {
	key_buf::<CurrentVersionKey<'_>>((room_id, Interfix))
}
