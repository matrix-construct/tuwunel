//! Check-only reads of room state.
//!
//! The live readers trust a room's state pointer and the event ID under a short
//! ID to decode. A damaged one panics there, or reads as its leading bytes. Any
//! other damaged row is an error to them, like a failed read.
//!
//! Integrity checks resolve state through here instead, where a damaged row is
//! `Mapped::Damaged`, and so is a pointer to a handle without a version. Only a
//! failed read ends a check. A room's current state is read here at the version
//! its pointer names, where the live readers take it from the current state's own
//! rows.

use std::str::from_utf8;

use futures::{TryFutureExt, future::ready};
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{
	Err, Error, Result, implement,
	result::NotFound,
	utils::{BoolExt, u64_from_bytes},
};

use super::Service;
use crate::rooms::{manifold::Version, timeline::Mapped};

/// Finds the event one tuple holds in the state a room's pointer names, from
/// storage alone.
///
/// `room_state_get_id` reads the tuple from the rows of the room's current state,
/// so the two agree while those rows are the pointer's state. Damage is
/// `Mapped::Damaged` here, where the live read panics, fails or accepts a row's
/// leading bytes. A failed read keeps its own error.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_state_get_id_checked(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<OwnedEventId>> {
	match self.room_state_checked(room_id).await? {
		| Mapped::Damaged => Ok(Mapped::Damaged),
		| Mapped::Event(state) =>
			self.state_get_id_checked(&state, event_type, state_key)
				.await,
	}
}

/// Resolves a room's current state to its version.
///
/// A room with no current state fails as `room_state_get_id` does. A state
/// pointer that does not decode, one to a handle without a version, and a meta row
/// that does not decode are each `Mapped::Damaged`. No cell is read yet.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_state_checked(&self, room_id: &RoomId) -> Result<Mapped<Version>> {
	let shortstatehash = self.services.db["roomid_shortstatehash"]
		.get(room_id)
		.map_ok(|value| u64_from_bytes(&value).ok())
		.await?;

	let Some(shortstatehash) = shortstatehash else {
		return Ok(Mapped::Damaged);
	};

	self.services
		.manifold
		.resolve(shortstatehash)
		.or_else(|error| ready(damage_as(error, None)))
		.map_ok(|version| version.map_or(Mapped::Damaged, Mapped::Event))
		.await
}

/// Answers `damage` for a failed manifold read that found its row but could not
/// decode it, and keeps a storage fault's error.
///
/// The database gives every storage fault as an I/O error, and a row's own
/// decoder never does.
fn damage_as<T>(error: Error, damage: T) -> Result<T> {
	error
		.is_io()
		.is_false()
		.then_some(damage)
		.ok_or(error)
}

/// Finds the event one tuple holds in a state, as `state_get_id` does, from storage
/// alone.
///
/// A tuple the state does not hold fails as there. A cell that does not decode,
/// or a short event id with no event id behind it or a damaged one, is
/// `Mapped::Damaged`, where the live reader fails, panics or decodes a prefix. A
/// failed read keeps its own error, which the live reader wraps for the event id.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, state))]
pub(crate) async fn state_get_id_checked(
	&self,
	state: &Version,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<OwnedEventId>> {
	let found = self
		.services
		.manifold
		.version_get(state, event_type, state_key)
		.map_ok(|shorteventid| shorteventid.map(Mapped::Event))
		.or_else(|error| ready(damage_as(error, Some(Mapped::Damaged))))
		.await?;

	let shorteventid = match found {
		| None => return Err!(Request(NotFound("Not found in room state"))),
		| Some(Mapped::Damaged) => return Ok(Mapped::Damaged),
		| Some(Mapped::Event(shorteventid)) => shorteventid,
	};

	let event_id = self.services.db["shorteventid_eventid"]
		.get(&shorteventid.to_be_bytes())
		.map_ok(|value| event_id(&value))
		.await
		.present()?
		.flatten();

	Ok(event_id.map_or(Mapped::Damaged, Mapped::Event))
}

fn event_id(value: &[u8]) -> Option<OwnedEventId> {
	from_utf8(value)
		.ok()
		.and_then(|id| EventId::parse(id).ok())
}
