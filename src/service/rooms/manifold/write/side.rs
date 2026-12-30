//! A side version lives in a group over one chain version, its anchor.
//!
//! The position of a group's first version is its id. A later version continues
//! the group only from its tail; any other branch opens a group of its own on the
//! same anchor.

#[cfg(test)]
mod tests;

use futures::TryStreamExt;
use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::{Result, debug, implement, result::NotFound, utils::BoolExt};
use tuwunel_database::{Interfix, Txn};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::rows::{Change, Changes, version_rows};
use crate::{
	globals::Permit,
	rooms::{
		manifold::{
			At, Service, Version,
			key::{encoded_cmp, key_buf},
			meta::{TailKey, decode_tail},
		},
		short::ShortStateHash,
		state::RoomMutexGuard,
	},
};

/// A side version prepared against its anchor, not yet staged.
///
/// Its handle is drawn only when it is staged.
#[derive(Debug)]
pub struct Grouped {
	pub(super) room_id: OwnedRoomId,

	pub(super) anchor: u64,

	pub(super) kind: GroupKind,

	pub(super) changes: Changes,
}

/// Whether a side version opens a group or continues one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GroupKind {
	/// A new group, whose id is the version's own position.
	New,

	/// The next version of a group, whose tail it extends.
	Continue(u64),
}

/// A branch's kind, its changes, and the count of group rows it restates.
type Branch = (GroupKind, Changes, usize);

/// Prepares a full state as a one-version group over a chain version.
///
/// One merge of the state with the anchor's finds the cells that differ.
/// `None` when they are equal: the anchor's handle names that state already.
///
/// # Errors
///
/// A failed or undecodable read of the anchor's meta row or state, or an
/// anchor that names no chain version of the room.
#[implement(Service)]
pub async fn prepare_group<'s, State>(
	&self,
	room_id: &RoomId,
	anchor: ShortStateHash,
	state: State,
) -> Result<Option<Grouped>>
where
	State: IntoIterator<Item = (&'s TypeStateKey, ShortEventId)> + Send,
{
	self.expect_chain(room_id, anchor).await?;

	let (changes, read) = self
		.difference(room_id, Some(anchor), state)
		.await?;

	let changed = changes.len();

	debug!(%room_id, anchor, read, restated = 0, changed, "Diffed a state against its anchor.");

	let prepared = changes.is_empty().is_false().then(|| Grouped {
		room_id: room_id.to_owned(),
		anchor,
		kind: GroupKind::New,
		changes,
	});

	Ok(prepared)
}

/// Prepares one cell's change over a version, under the room's state lock.
///
/// Over a chain version it opens a one-version group. Over a side version it
/// continues the version's group when the version is the group's tail, and
/// otherwise opens a group on the same anchor that restates the group's rows as
/// the version reads them. The caller holds the state lock of the version's
/// room and commits each branch of a group before it prepares the next, so the
/// tail read here is still the tail when the version commits.
///
/// # Errors
///
/// A failed or undecodable read of the group's tail row or of its rows.
#[implement(Service)]
pub async fn prepare_branch(
	&self,
	base: &Version,
	change: Change,
	_state_lock: &RoomMutexGuard,
) -> Result<Grouped> {
	let Version { room_id, at } = base;
	let (kind, changes, restated) = match *at {
		| At::Chain(_) => (GroupKind::New, [change].into(), 0),
		| At::Side { group, position, .. } =>
			self.branched(room_id, group, position, change)
				.await?,
	};

	let anchor = at.anchor();

	debug!(%room_id, anchor, read = restated, restated, "Prepared a side version.");

	Ok(Grouped {
		room_id: room_id.clone(),
		anchor,
		kind,
		changes,
	})
}

/// Stages a prepared side version into the caller's write.
///
/// Its handle is drawn here; the caller drops the count once its write
/// commits. A continuation moves its group's tail in the same write.
#[implement(Service)]
pub fn stage_group(
	&self,
	txn: Txn,
	Grouped { room_id, anchor, kind, changes }: Grouped,
) -> (Txn, ShortStateHash, Permit) {
	let count = self.services.globals.next_count();
	let position = *count;
	let group = match kind {
		| GroupKind::New => position,
		| GroupKind::Continue(group) => group,
	};

	let at = At::Side { group, position, anchor };
	let txn = self.stage_rows(txn, version_rows(&room_id, at, &changes));

	(txn, position, count)
}

/// Returns the rows the version writes in its group, in stored cell order.
///
/// A new group's rows are its state's changes over the anchor, a copy's
/// restated rows included; a continuation's are its changes over the group's
/// tail. Each cell appears once; a change with no event leaves its cell absent
/// at the version.
#[implement(Grouped)]
#[inline]
#[must_use]
pub fn changes(&self) -> &[Change] { &self.changes }

/// Continues a side version's group when the version is its tail; otherwise
/// restates the group's rows as the version reads them, the change laid over.
///
/// The count returned is of the group rows restated, taken before the change is
/// laid over them; a continuation restates none.
#[implement(Service)]
async fn branched(
	&self,
	room_id: &RoomId,
	group: u64,
	position: u64,
	change: Change,
) -> Result<Branch> {
	if self.group_tail(group).await? == position {
		return Ok((GroupKind::Continue(group), [change].into(), 0));
	}

	let rows: Changes = self
		.group_full(room_id, group, position)
		.try_collect()
		.await?;

	let restated = rows.len();

	Ok((GroupKind::New, overlaid(rows, change), restated))
}

/// Reads a group's tail: the position of its newest version.
///
/// A group with no tail row has one version, its id. A failed read and a value
/// that does not decode are errors, never that one version.
#[implement(Service)]
async fn group_tail(&self, group: u64) -> Result<u64> {
	let key = key_buf::<TailKey>((group, Interfix));
	let tail = self.db.shortstatehash_statemeta.get(&key).await;

	#[cfg(test)]
	let tail = self.tail_read.read(tail);

	tail.present()?
		.map_or(Ok(group), |tail| decode_tail(&tail))
}

fn overlaid(mut rows: Changes, (cell, event): Change) -> Changes {
	match rows.binary_search_by(|(row, _)| encoded_cmp(row, &cell)) {
		| Ok(at) => rows[at].1 = event,
		| Err(at) => rows.insert(at, (cell, event)),
	}

	rows
}
