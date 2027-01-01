//! A chain version is prepared against the room's tail, read under the room's
//! state lock, and staged later in the event's write.
//!
//! A prepare writes nothing: it records the tail it read as the version's
//! parent.

#[cfg(test)]
mod tests;

use std::{iter::Peekable, vec};

use futures::FutureExt;
use ruma::{RoomId, events::StateEventType};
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
/// the room's state stays at the tail's handle. A room without state always
/// gets a version, so one of the two is present.
#[derive(Debug)]
pub struct Prepared {
	/// The room's tail when the state was prepared.
	///
	/// It is `None` for a room without state.
	pub tail: Option<ShortStateHash>,

	/// The version to stage in the event's write.
	///
	/// It is `None` when the room's state stays at the tail.
	pub version: Option<Chained>,
}

/// A chain version prepared against its parent, not yet staged.
///
/// It holds the cells it changes and the parent it was computed against; its
/// position is drawn only when it is staged, and the stage names its room.
#[derive(Debug)]
pub struct Chained {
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

impl From<Option<ShortStateHash>> for Parent {
	fn from(tail: Option<ShortStateHash>) -> Self { tail.map_or(Self::Absent, Self::Committed) }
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
	let tail = self.pointer(room_id).await?;
	let replaced = self
		.read_replaced(room_id, tail, kind, state_key)
		.await?;

	let version = cell_version(tail.into(), replaced, (kind, state_key), event);

	Ok(Prepared { tail, version })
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
	let minted = tail.is_none() || !changes.is_empty();
	let version = minted.then(|| Chained {
		parent: tail.into(),
		changes,
		replaced: None,
	});

	Ok(Prepared { tail, version })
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

	let parent = match first.version {
		| Some(_) => Parent::Staged,
		| None => first.tail.into(),
	};

	Ok(cell_version(parent, replaced, (kind, state_key), event))
}

/// The cells the prepared state changes.
///
/// They are those of its version; a kept state changes none.
#[implement(Prepared)]
#[inline]
#[must_use]
pub fn changes(&self) -> &[Change] {
	self.version
		.as_ref()
		.map_or(&[], Chained::changes)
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
pub(crate) async fn pointer(&self, room_id: &RoomId) -> Result<Option<ShortStateHash>> {
	self.services
		.state
		.get_room_shortstatehash(room_id)
		.map(NotFound::present)
		.await
}

/// Reads the value a cell has at the tail.
///
/// A room without state has no value for a new version to replace.
#[implement(Service)]
async fn read_replaced(
	&self,
	room_id: &RoomId,
	tail: Option<ShortStateHash>,
	kind: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let Some(tail) = tail else {
		return Ok(None);
	};

	self.expect_chain(room_id, tail).await?;
	self.chain_get(room_id, kind, state_key, tail)
		.await
}

/// Builds the version that sets one cell to an event.
///
/// It is `None` when the event is the value it would replace.
fn cell_version(
	parent: Parent,
	replaced: Option<ShortEventId>,
	(kind, state_key): (&StateEventType, &str),
	event: ShortEventId,
) -> Option<Chained> {
	replaced.ne(&Some(event)).then(|| Chained {
		parent,
		changes: [((kind.clone(), StateKey::from(state_key)), Some(event))].into(),
		replaced,
	})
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
/// value at the tail, which is the first's parent.
#[implement(Service)]
async fn read_after(
	&self,
	room_id: &RoomId,
	first: &Prepared,
	kind: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let staged = first
		.version
		.as_ref()
		.and_then(|first| first.change_at(&kind.to_cow_str(), state_key));

	if let Some((_, value)) = staged {
		return Ok(*value);
	}

	self.read_replaced(room_id, first.tail, kind, state_key)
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
