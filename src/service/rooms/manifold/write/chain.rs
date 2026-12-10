//! A chain version is prepared against the room's tail, read under the room's
//! state lock, and staged later in the event's write.
//!
//! A prepare writes nothing: it records the tail it read as the version's
//! parent.

#[cfg(test)]
mod tests;

use std::{iter::Peekable, vec};

use futures::FutureExt;
use ruma::{OwnedRoomId, RoomId, events::StateEventType};
use tuwunel_core::{
	Err, Result, error, implement, itertools::Itertools, result::NotFound,
	utils::stream::TryReadyExt,
};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use super::rows::{Change, Changes};
use crate::rooms::{
	manifold::{
		At, Service, Version,
		key::{cell_cmp, encoded_cmp},
	},
	short::ShortStateHash,
};

/// A full state's cells in stored order, consumed as the merge passes them.
type Wanted<'s> = Peekable<vec::IntoIter<(&'s TypeStateKey, ShortEventId)>>;

/// A merge's progress: the changes found, the cells not yet merged, and the
/// base's cells read.
type Merge<'s> = (Changes, Wanted<'s>, usize);

/// A room's state as a writer prepared it: unchanged, or a new chain version.
///
/// A change that leaves every cell as the tail holds it mints no version, and
/// the room's state stays at the tail's handle.
#[derive(Debug)]
pub enum Prepared {
	/// The room's state stays as it is, at the tail's handle.
	Kept(ShortStateHash),

	/// A new chain version, to stage in the event's write.
	New(Box<Chained>),
}

/// A chain version prepared against its parent, not yet staged.
///
/// It holds the cells it changes and the parent it was computed against; its
/// position is drawn only when it is staged.
#[derive(Debug)]
pub struct Chained {
	pub(super) room_id: OwnedRoomId,

	pub(super) parent: Parent,

	pub(super) changes: Changes,

	replaced: Option<ShortEventId>,
}

/// What a prepared version was computed against.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Parent {
	/// No state: the room's first chain version.
	Absent,

	/// The room's committed tail.
	Committed(ShortStateHash),

	/// The version staged before it in the same write.
	Staged,
}

/// Prepares one event's cell against the room's tail.
///
/// One point read finds the cell's value at the tail; an event already there
/// keeps the room's state. A room without state takes the event as its first
/// version. The caller holds the room's state lock, so no other writer moves
/// the tail before the version is staged.
///
/// # Errors
///
/// A failed or undecodable read of the pointer or the cell, or a pointer whose
/// handle names no chain version of the room.
#[implement(Service)]
pub async fn prepare_cell(
	&self,
	room_id: &RoomId,
	kind: &StateEventType,
	state_key: &str,
	event: ShortEventId,
) -> Result<Prepared> {
	let parent = self
		.pointer(room_id)
		.await?
		.map_or(Parent::Absent, Parent::Committed);

	let replaced = self
		.read_replaced(room_id, parent, kind, state_key)
		.await?;

	if let Parent::Committed(tail) = parent
		&& replaced == Some(event)
	{
		return Ok(Prepared::Kept(tail));
	}

	let cell = (kind.clone(), StateKey::from(state_key));
	let version = Chained {
		room_id: room_id.to_owned(),
		parent,
		changes: [(cell, Some(event))].into(),
		replaced,
	};

	Ok(Prepared::New(Box::new(version)))
}

/// Prepares a full state against the room's tail.
///
/// One merge of the state with the tail's, both in stored order, finds the
/// cells that differ; the tail's own state keeps it. A room without state takes
/// the whole state as its first version.
///
/// # Errors
///
/// A failed or undecodable read of the pointer or of the tail's state, or a
/// pointer whose handle names no chain version of the room.
#[implement(Service)]
pub async fn prepare_full<'s, State>(&self, room_id: &RoomId, state: State) -> Result<Prepared>
where
	State: IntoIterator<Item = (&'s TypeStateKey, ShortEventId)> + Send,
{
	let tail = self.pointer(room_id).await?;

	if let Some(tail) = tail {
		self.expect_chain(room_id, tail).await?;
	}

	let (changes, _) = self.difference(room_id, tail, state).await?;

	if let Some(tail) = tail
		&& changes.is_empty()
	{
		return Ok(Prepared::Kept(tail));
	}

	let version = Chained {
		room_id: room_id.to_owned(),
		parent: tail.map_or(Parent::Absent, Parent::Committed),
		changes,
		replaced: None,
	};

	Ok(Prepared::New(Box::new(version)))
}

/// Prepares the second transition of one write against the first: one event's
/// cell.
///
/// When the first transition changes the cell, an explicit removal included,
/// that change is the value the second replaces; otherwise the second reads the
/// cell at the first's parent. `None` when that value is already the event.
/// After a first that kept the room's state, the second's parent is the tail;
/// after a new first, it is the first, staged before it.
///
/// # Errors
///
/// A failed or undecodable read of the cell at the tail, or a tail that names
/// no chain version of the room.
#[implement(Service)]
pub async fn prepare_next(
	&self,
	room_id: &RoomId,
	first: &Prepared,
	kind: &StateEventType,
	state_key: &str,
	event: ShortEventId,
) -> Result<Option<Chained>> {
	let replaced = self
		.read_after(room_id, first, kind, state_key)
		.await?;

	let version = replaced.ne(&Some(event)).then(|| Chained {
		room_id: room_id.to_owned(),
		parent: first.next_parent(),
		changes: [((kind.clone(), StateKey::from(state_key)), Some(event))].into(),
		replaced,
	});

	Ok(version)
}

/// The cells the version changes.
///
/// They are in stored order, each once; a cell absent at the version has no
/// event.
#[implement(Chained)]
#[inline]
#[must_use]
pub fn changes(&self) -> &[Change] { &self.changes }

/// The value the version replaces at its event's cell, when one cell is
/// prepared.
///
/// `None` when the cell is absent at the parent, the room's first version
/// included.
#[implement(Chained)]
#[inline]
#[must_use]
pub fn replaced(&self) -> Option<ShortEventId> { self.replaced }

/// Reads the room's state pointer; `None` when the room has none.
///
/// Only a missing pointer reads as none: a failed read is an error, never a
/// room without state.
#[implement(Service)]
pub(super) async fn pointer(&self, room_id: &RoomId) -> Result<Option<ShortStateHash>> {
	self.services
		.state
		.get_room_shortstatehash(room_id)
		.map(NotFound::present)
		.await
}

/// Reads the value a cell has at the parent; a room without state has none.
#[implement(Service)]
async fn read_replaced(
	&self,
	room_id: &RoomId,
	parent: Parent,
	kind: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let Parent::Committed(tail) = parent else {
		return Ok(None);
	};

	self.expect_chain(room_id, tail).await?;
	self.chain_get(room_id, kind, state_key, tail)
		.await
}

/// Checks that a handle names a chain version of the room, else refuses.
///
/// A handle with no meta row, one naming a side version, and one naming
/// another room's version are all damage in the room's state.
#[implement(Service)]
pub(super) async fn expect_chain(&self, room_id: &RoomId, handle: ShortStateHash) -> Result {
	let version = self.resolve(handle).await?;

	if let Some(Version { room_id: owner, at: At::Chain(_) }) = &version
		&& owner == room_id
	{
		return Ok(());
	}

	error!(%room_id, handle, ?version, "A state handle names no chain version of its room.");

	let message = "a state handle names no chain version of its room";
	let room_id = room_id.to_owned();

	Err!(InconsistentRoomState(message, room_id))
}

/// Finds the changes from the chain state at `base`, or from no state, to a
/// full state, and counts the base's cells read.
///
/// The state names each cell once, in any order. The changes are in stored
/// order; a cell the state lacks is removed.
#[implement(Service)]
pub(super) async fn difference<'s, State>(
	&self,
	room_id: &RoomId,
	base: Option<u64>,
	state: State,
) -> Result<(Changes, usize)>
where
	State: IntoIterator<Item = (&'s TypeStateKey, ShortEventId)> + Send,
{
	let merge = (Changes::new(), wanted(state), 0);
	let (changes, rest, read) = match base {
		| None => merge,
		| Some(base) =>
			self.chain_full(room_id, base)
				.ready_try_fold(merge, |merge, cell| Ok(fold_cell(merge, cell)))
				.await?,
	};

	Ok((appended(changes, rest), read))
}

fn wanted<'s, State>(state: State) -> Wanted<'s>
where
	State: IntoIterator<Item = (&'s TypeStateKey, ShortEventId)>,
{
	state
		.into_iter()
		.sorted_unstable_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.peekable()
}

/// Folds one base cell into the changes.
///
/// The wanted cells sorting before it are added; then the cell is kept when
/// the state holds the same event there, changed when it holds another, and
/// removed when it holds none.
fn fold_cell(
	(mut changes, mut wanted, read): Merge<'_>,
	(cell, event): (TypeStateKey, ShortEventId),
) -> Merge<'_> {
	changes.extend(
		wanted
			.peeking_take_while(|(next, _)| encoded_cmp(next, &cell).is_lt())
			.map(addition),
	);

	let value = wanted
		.next_if(|(next, _)| encoded_cmp(next, &cell).is_eq())
		.map(|(_, event)| event);

	if value != Some(event) {
		changes.push((cell, value));
	}

	(changes, wanted, read.saturating_add(1))
}

fn appended(mut changes: Changes, rest: Wanted<'_>) -> Changes {
	changes.extend(rest.map(addition));
	changes
}

fn addition((cell, event): (&TypeStateKey, ShortEventId)) -> Change {
	(cell.clone(), Some(event))
}

/// Reads the value a cell has once the first version of a write is staged.
///
/// It is the first's change when the first changes the cell, else the cell's
/// value at the first's parent.
#[implement(Service)]
async fn read_after(
	&self,
	room_id: &RoomId,
	first: &Prepared,
	kind: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let parent = match first {
		| Prepared::Kept(tail) => Parent::Committed(*tail),
		| Prepared::New(first) => {
			debug_assert_eq!(first.room_id, room_id, "a write's versions are of one room");

			if let Some((_, value)) = first.change_at(&kind.to_cow_str(), state_key) {
				return Ok(*value);
			}

			first.parent
		},
	};

	self.read_replaced(room_id, parent, kind, state_key)
		.await
}

/// Finds the version's change at a cell, when it changes the cell.
///
/// The search relies on the changes being in stored order.
#[implement(Chained)]
fn change_at(&self, kind: &str, state_key: &str) -> Option<&Change> {
	self.changes
		.binary_search_by(|((changed, key), _)| {
			cell_cmp((&changed.to_cow_str(), key), (kind, state_key))
		})
		.ok()
		.and_then(|index| self.changes.get(index))
}

/// Returns the parent of a version prepared after this one in the same write.
///
/// It is the tail when this keeps the room's state, else this version, staged
/// before it.
#[implement(Prepared)]
const fn next_parent(&self) -> Parent {
	match self {
		| Self::Kept(tail) => Parent::Committed(*tail),
		| Self::New(_) => Parent::Staged,
	}
}
