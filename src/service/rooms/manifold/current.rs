//! A room's current state: a row per present cell, and a version row naming the
//! chain version those cells are.
//!
//! A live write changes them with the room's pointer, and the startup migration
//! fills them ahead of it. The version row sorts before every cell, so one scan
//! reads both.

use ruma::RoomId;
use tuwunel_core::{Result, implement, utils::stream::TryReadyExt};
use tuwunel_database::{Interfix, KeyBuf, Txn};

use super::{
	Current, Service,
	key::{CurrentVersionKey, key_buf},
	write::{inserted, removed},
};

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

// Every cell's key starts with it, so it is also the prefix of a scan.
fn version_key(room_id: &RoomId) -> KeyBuf {
	key_buf::<CurrentVersionKey<'_>>((room_id, Interfix))
}
