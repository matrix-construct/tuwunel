//! An event's before-state, settled under its room's state lock.
//!
//! It is a committed version the event's derivation names, or a side version
//! minted for the event over one state prev's before-state with that prev's
//! cell set, staged in the event's write. A prev with no row of its own, as the
//! room's create event, an outlier, a backfilled event or a fallback knock, is
//! never named here.

#[cfg(test)]
mod tests;

use ruma::{RoomId, events::StateEventType};
use tuwunel_core::{Err, Result, error, implement};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::side::Grouped;
use crate::rooms::{
	manifold::{Service, Version},
	short::ShortStateHash,
	state::RoomMutexGuard,
};

/// What an event's state derivation found, off the room's lock.
#[derive(Debug)]
pub enum Derived<'a> {
	/// One state prev, as one read of its row found it, borrowed from the
	/// caller.
	Prev(&'a Prev),

	/// A committed version: a non-state prev's before-state, or a memo's hit.
	Handle(ShortStateHash),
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
/// checked against and records nothing.
///
/// # Errors
///
/// A failed or undecodable read of the prev's row, a meta row or a version's
/// rows; a prev with no row; or a base naming no version of the room.
#[implement(Service)]
pub async fn before_state(
	&self,
	room_id: &RoomId,
	derived: &Derived<'_>,
	cell: Option<(&StateEventType, &str)>,
	state_lock: &RoomMutexGuard,
) -> Result<Before> {
	match derived {
		| Derived::Handle(handle) => Ok(Before::Committed(*handle)),
		| Derived::Prev(prev) =>
			self.prev_before(room_id, prev, cell, state_lock)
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
		.await?;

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
