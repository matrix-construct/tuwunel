//! An event's before-state, settled under its room's state lock.
//!
//! It is a committed version the event's derivation names, or a side version
//! minted for the event: one state prev's before-state with that prev's cell
//! set, or a derived state grouped on the room's tail. A minted version is staged
//! in the event's write, unless a memo has it written ahead. A prev with no row
//! of its own, as the room's create event, an outlier, a backfilled event or a
//! fallback knock, is never named here.

#[cfg(test)]
mod tests;

use ruma::{EventId, RoomId, events::StateEventType};
use tuwunel_core::{Err, Result, error, implement};
use tuwunel_database::Txn;
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey, room::state::resolution::StateMap};

use super::side::Grouped;
use crate::{
	globals::Permit,
	rooms::{
		manifold::{Service, Version},
		short::ShortStateHash,
		state::RoomMutexGuard,
	},
};

/// What an event's state derivation found, off the room's lock.
///
/// An event whose one prev has no row, the create event's children among them,
/// derives a full state instead, which it passes as `State`.
#[derive(Debug)]
pub enum Derived<'a> {
	/// One state prev, as one read of its row found it, borrowed from the
	/// caller.
	Prev(&'a Prev),

	/// A committed version: a non-state prev's before-state, or a memo's hit.
	Handle(ShortStateHash),

	/// Several prevs resolved, or fetched state: a full state, borrowed from
	/// the caller.
	State(&'a StateMap<ShortEventId>),
}

/// One state prev as the derivation read it.
///
/// Both states come from one read of the prev's row, which the rule reads again
/// under the lock.
#[derive(Debug)]
pub struct Prev {
	/// The prev's short ID.
	pub event: ShortEventId,

	/// The prev's cell.
	pub cell: TypeStateKey,

	/// The prev's before-state as the derivation read it.
	pub base: ShortStateHash,

	/// The prev's after-state as the derivation read it, when recorded.
	pub after: Option<ShortStateHash>,
}

/// An event's before-state as the rule settles it under the room's lock.
///
/// A staged version has no handle until its write draws one. It carries the
/// event at the incoming event's own cell in the state it stages, if any, for
/// the replaced-state read.
#[derive(Debug)]
pub enum Before {
	/// A committed version.
	Committed(ShortStateHash),

	/// A side version to stage in the event's write.
	Staged {
		/// The version, prepared over its base.
		grouped: Box<Grouped>,

		/// The prev and its before-state, when the prev's row is to record the
		/// version as its after-state.
		prev_to_record: Option<(ShortEventId, ShortStateHash)>,

		/// The event's own cell in the staged state, for the event's
		/// replaced-state read.
		replaced: Option<ShortEventId>,
	},
}

/// Settles an event's before-state from its derivation, under the room's state
/// lock.
///
/// A state prev's row is read again: while its before-state is the one derived,
/// its after-state is the answer when recorded, and otherwise the prev's cell is
/// set over that before-state as a side version whose write records it on the
/// prev's row. A prev whose row changed since keeps the version the event was
/// checked against and records nothing. A derived state that differs from the
/// room's tail is grouped on the tail. Given a memo, which only a derived state
/// reads, a write ahead of the event's stores that group with the memo naming
/// it, or the memo alone naming the tail; without one, the event's write stores
/// the group.
///
/// # Errors
///
/// A failed or undecodable read of the prev's row, a pointer, a meta row or a
/// version's rows; a prev with no row; a base naming no version of the room; or
/// a derived state for a room without state.
#[implement(Service)]
pub async fn before_state(
	&self,
	room_id: &RoomId,
	derived: &Derived<'_>,
	cell: Option<(&StateEventType, &str)>,
	memo: Option<&EventId>,
	state_lock: &RoomMutexGuard,
) -> Result<Before> {
	match derived {
		| Derived::Handle(handle) => Ok(Before::Committed(*handle)),
		| Derived::Prev(prev) =>
			self.prev_before(room_id, prev, cell, state_lock)
				.await,
		| Derived::State(state) =>
			self.state_before(room_id, state, cell, memo)
				.await,
	}
}

/// Returns the committed version, when the before-state is one.
///
/// A staged version has none until its write is staged.
#[implement(Before)]
#[must_use]
pub fn handle(&self) -> Option<ShortStateHash> {
	match self {
		| Self::Committed(handle) => Some(*handle),
		| Self::Staged { .. } => None,
	}
}

/// Stages an event's before-state into its write: nothing for a committed one,
/// else the side version and, when recorded, the prev's after-state.
///
/// Returns the before-state's handle, and a staged version's count, which the
/// caller holds until its write commits unless an older count it holds covers
/// it.
#[implement(Service)]
pub fn stage_before_state(
	&self,
	txn: Txn,
	before: Before,
) -> (Txn, ShortStateHash, Option<Permit>) {
	let (grouped, prev_to_record) = match before {
		| Before::Committed(handle) => return (txn, handle, None),
		| Before::Staged { grouped, prev_to_record, .. } => (grouped, prev_to_record),
	};

	let (txn, handle, count) = self.stage_group(txn, *grouped);
	let txn = match prev_to_record {
		| Some((prev, base)) =>
			self.services
				.state
				.stage_event_state(txn, prev, base, Some(handle)),
		| None => txn,
	};

	(txn, handle, Some(count))
}

/// Settles the before-state over one state prev.
///
/// If the re-read row's before-state is the derived one, the row's after-state
/// is the answer when present; if it changed, the after-state the derivation
/// read is, when present. Without either, the prev's cell is set over the
/// derived before-state, and the prev's row records the new version only while
/// its before-state is unchanged.
#[implement(Service)]
async fn prev_before(
	&self,
	room_id: &RoomId,
	prev: &Prev,
	cell: Option<(&StateEventType, &str)>,
	state_lock: &RoomMutexGuard,
) -> Result<Before> {
	let row = self
		.services
		.state
		.get_event_state(prev.event)
		.await;

	#[cfg(test)]
	let row = self.prev_row.read(row);

	let row = row?;
	let unchanged = row.before == prev.base;
	let after = if unchanged { row.after } else { prev.after };

	if let Some(after) = after {
		return Ok(Before::Committed(after));
	}

	let version = self.expect_version(room_id, prev.base).await?;
	let (prev_kind, prev_key) = &prev.cell;
	let replaced = match cell {
		| None => None,
		| Some((kind, state_key)) if kind == prev_kind && state_key == prev_key.as_str() =>
			Some(prev.event),
		| Some((kind, state_key)) =>
			self.version_get(&version, kind, state_key)
				.await?,
	};

	let change = (prev.cell.clone(), Some(prev.event));
	let grouped = self
		.prepare_branch(&version, change, state_lock)
		.await?;

	let grouped = Box::new(grouped);
	let prev_to_record = unchanged.then_some((prev.event, prev.base));

	Ok(Before::Staged { grouped, prev_to_record, replaced })
}

/// Resolves a handle to a version of the room, else refuses.
///
/// A handle with no meta row, and one naming another room's version, are
/// damage in the room's state.
#[implement(Service)]
async fn expect_version(&self, room_id: &RoomId, handle: ShortStateHash) -> Result<Version> {
	match self.resolve(handle).await? {
		| Some(version) if version.room_id == room_id => Ok(version),
		| version => {
			error!(%room_id, handle, ?version, "A state handle names no state version.");

			let message = "a state handle names no state version";
			let room_id = room_id.to_owned();

			Err!(InconsistentRoomState(message, room_id))
		},
	}
}

/// Groups a derived state on the room's tail.
///
/// A state equal to the tail's is the tail's version. With a memo the group is
/// written ahead, the memo naming it, or the memo alone names the tail; without
/// one the group is staged in the event's write.
#[implement(Service)]
async fn state_before(
	&self,
	room_id: &RoomId,
	state: &StateMap<ShortEventId>,
	cell: Option<(&StateEventType, &str)>,
	memo: Option<&EventId>,
) -> Result<Before> {
	let Some(tail) = self.pointer(room_id).await? else {
		error!(%room_id, "An event's room has no state.");

		let message = "an event's room has no state";
		let room_id = room_id.to_owned();

		return Err!(InconsistentRoomState(message, room_id));
	};

	let cells = state.iter().map(|(cell, event)| (cell, *event));
	let grouped = self.prepare_group(room_id, tail, cells).await?;
	let entry = |(kind, state_key): (&StateEventType, &str)| {
		let cell = (kind.clone(), StateKey::from(state_key));

		state.get(&cell).copied()
	};

	match (grouped, memo) {
		| (None, None) => Ok(Before::Committed(tail)),
		| (grouped, Some(memo)) => Ok(Before::Committed(self.write_memo(grouped, tail, memo))),
		| (Some(grouped), None) => {
			let grouped = Box::new(grouped);
			let replaced = cell.and_then(entry);

			Ok(Before::Staged { grouped, prev_to_record: None, replaced })
		},
	}
}

/// Writes a resolved state ahead of the event that needs it, with the memo
/// naming it, in one write of its own.
///
/// A state equal to its anchor writes the memo alone, naming the anchor. A
/// staged version's count is held until the write commits.
#[implement(Service)]
#[must_use]
pub fn write_memo(
	&self,
	grouped: Option<Grouped>,
	anchor: ShortStateHash,
	memo: &EventId,
) -> ShortStateHash {
	let txn = self.services.db.txn();
	let (txn, handle, count) = match grouped {
		| None => (txn, anchor, None),
		| Some(grouped) => {
			let (txn, handle, count) = self.stage_group(txn, grouped);

			(txn, handle, Some(count))
		},
	};

	self.services
		.event_handler
		.stage_resolved_state(txn, memo, handle)
		.execute();

	drop(count);

	handle
}
