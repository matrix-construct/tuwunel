//! Reads a room's current state from the rows that hold it.
//!
//! A room without current state is an error. A read of one cell returns the not-found
//! error of a missing state pointer, and a database error where the pointer's state
//! has no rows. A stream yields one database error for either, and ends.

#[cfg(test)]
mod tests;

use futures::{FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{OwnedEventId, RoomId, events::StateEventType};
use serde::Deserialize;
use tuwunel_core::{Err, Result, at, err, implement, utils::stream::TryReadyExt};
use tuwunel_matrix::{Event, Pdu, StateKey};

use super::state::{TypeEntry, keyed, keys};
use crate::rooms::short::ShortEventId;

/// Deserializes one current state event's content.
///
/// The event is selected by `(event_type, state_key)`. State lookup, timeline
/// lookup, and content errors are returned to the caller.
#[implement(super::Service)]
pub async fn room_state_get_content<T>(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<T>
where
	T: for<'de> Deserialize<'de> + Send,
{
	self.room_state_get(room_id, event_type, state_key)
		.await
		.and_then(|event| event.get_content())
}

/// Streams current state events of one type.
///
/// Failure to find the room's current state is yielded as an error. Entries that
/// cannot be read, missing reverse mappings and unavailable PDUs are skipped.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_state_type_pdus<'a>(
	&'a self,
	room_id: &'a RoomId,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<impl Event>> + Send + 'a {
	self.room_state_type(room_id, event_type)
		.map_ok(|cells| self.type_pdus(cells).map(Ok))
		.try_flatten_stream()
}

/// Reads one type's cells in a room's current state, for its streams to resolve.
///
/// The error is the one they yield for a room without current state.
#[implement(super::Service)]
async fn room_state_type<'a>(
	&'a self,
	room_id: &RoomId,
	event_type: &StateEventType,
) -> Result<impl Stream<Item = Result<TypeEntry>> + Send + use<'a>> {
	self.services
		.manifold
		.current_type(room_id, event_type)
		.map(|cells| held(room_id, cells))
		.await
}

/// Streams the room's full current state with type and state keys.
///
/// Failure to find the room's current state is yielded as an error. Entries
/// whose IDs, PDUs, or state keys cannot be resolved are skipped.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_state_full<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<((StateEventType, StateKey), impl Event)>> + Send + 'a {
	self.room_state_full_pdus(room_id)
		.ready_try_filter_map(|pdu| Ok(keyed(pdu)))
}

/// Streams every resolvable PDU in the room's current state.
///
/// Failure to find the room's current state is yielded as an error. Individual
/// state entries with missing reverse mappings or PDUs are skipped.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_state_full_pdus<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<impl Event>> + Send + 'a {
	self.services
		.manifold
		.current_full(room_id)
		.map(move |current| held(room_id, current))
		.map_ok(|(_, cells)| self.full_pdus(cells.map_ok(at!(1))).map(Ok))
		.try_flatten_stream()
}

/// Returns the event ID for one current state tuple.
///
/// The room's current state must hold an event for `(event_type, state_key)`,
/// whose short ID must resolve.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn room_state_get_id(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<OwnedEventId> {
	self.room_state_get_shortid(room_id, event_type, state_key)
		.and_then(|shorteventid| {
			self.services
				.short
				.get_eventid_from_short(shorteventid)
		})
		.await
}

/// Returns the short event ID of one current state tuple.
///
/// The room's state pointer is read first, and a room without one fails with that
/// read's error. An absent tuple is not found. A pointer whose current state has no
/// rows is a database error, so a lost state never reads as one without the tuple.
#[implement(super::Service)]
async fn room_state_get_shortid(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<ShortEventId> {
	self.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let manifold = &self.services.manifold;
	let cell = manifold
		.current_get(room_id, event_type, state_key)
		.await?;

	if let Some(shorteventid) = cell {
		return Ok(shorteventid);
	}

	let version = manifold.current_version(room_id).await;

	held(room_id, version)?;

	Err!(Request(NotFound("Not found in room state")))
}

/// Streams state keys and event IDs for one current state event type.
///
/// Failure to find the room's current state, to read an entry, or to resolve its
/// short IDs is yielded as an error beside the entries that resolved.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_state_keys_with_ids<'a>(
	&'a self,
	room_id: &'a RoomId,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<(StateKey, OwnedEventId)>> + Send + 'a {
	self.room_state_type(room_id, event_type)
		.map_ok(|cells| self.keys_with_ids(cells))
		.try_flatten_stream()
}

/// Streams state keys for one current state event type.
///
/// Failure to find the room's current state is yielded as an error, and an entry
/// that cannot be read is omitted.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn room_state_keys<'a>(
	&'a self,
	room_id: &'a RoomId,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<StateKey>> + Send + 'a {
	self.room_state_type(room_id, event_type)
		.map_ok(|cells| keys(cells).map(Ok))
		.try_flatten_stream()
}

/// Returns one current state PDU.
///
/// The event is selected by `(event_type, state_key)`. State, short-ID, and
/// timeline lookup failures are returned to the caller.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn room_state_get(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Pdu> {
	let event_id = self
		.room_state_get_id(room_id, event_type, state_key)
		.await?;

	self.services.timeline.get_pdu(&event_id).await
}

/// Takes the current state a read found.
///
/// A failed read and a room without current state each become the database error
/// that names the room.
fn held<Current>(room_id: &RoomId, current: Result<Option<Current>>) -> Result<Current> {
	current
		.and_then(|current| {
			current.ok_or_else(|| err!(Request(NotFound("Not found in database"))))
		})
		.map_err(|e| err!(Database("Missing state for {room_id:?}: {e:?}")))
}
