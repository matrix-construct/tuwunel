//! A side version lives in a group over one chain version, its anchor.
//!
//! The position of a group's first version is its id. A later version continues
//! the group only from its tail; any other branch opens a group of its own on the
//! same anchor.

#[cfg(test)]
mod tests;

use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::{Result, debug, implement, utils::BoolExt};
use tuwunel_database::Txn;
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::rows::{Change, Changes, version_rows};
use crate::{
	globals::Permit,
	rooms::{
		manifold::{At, Service},
		short::ShortStateHash,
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
	#[expect(
		dead_code,
		reason = "a branch continues a group from the next commit"
	)]
	Continue(u64),
}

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
