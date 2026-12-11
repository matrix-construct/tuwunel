//! Reads the event each state row names, through its stored copy.

use std::str::from_utf8;

use futures::{FutureExt, TryFutureExt};
use ruma::{EventId, OwnedRoomId, RoomId, events::StateEventType};
use serde::Deserialize;
use tuwunel_core::{Result, implement, utils::BoolExt};
use tuwunel_matrix::{ShortEventId, StateKey};

use super::EventFault;
use crate::{
	Services,
	integrity::{short_ids::state::lookup as fetch, undecodable_as},
	rooms::timeline::Mapped,
};

pub(super) const EVENT_IDS: &str = "shorteventid_eventid";

/// What an event's stored copy says of its cell.
///
/// An event with no state key sets no cell, and a copy with no room id names
/// no room, so neither matches a row.
#[derive(Deserialize)]
struct Stored {
	room_id: Option<OwnedRoomId>,

	#[serde(rename = "type")]
	kind: StateEventType,

	state_key: Option<StateKey>,
}

/// Why a check read no event.
///
/// An event that is not stored, or whose id is unmapped, is `Missing`.
#[derive(Clone, Copy)]
enum Unread {
	Missing,
	Unreadable,
	Damaged,
}

type Lookup = Result<Stored, Unread>;

/// Says how a row's event fails the row's cell, if it does.
///
/// An event of another cell or room, or one that does not read, is a fault
/// wherever it is. A missing one is a fault only in a room with a pointer: a
/// room with rows and no pointer may name events a purge removed.
pub(super) async fn row_event(
	services: &Services,
	room_id: &RoomId,
	(kind, state_key): (&str, &str),
	shorteventid: ShortEventId,
	pointed: bool,
) -> Result<Option<EventFault>> {
	lookup(services, shorteventid)
		.map_ok(|lookup| match lookup {
			| Ok(stored) => stored
				.holds(room_id, kind, state_key)
				.is_false()
				.then_some(EventFault::Misfiled),
			| Err(Unread::Missing) => pointed.then_some(EventFault::Missing),
			| Err(Unread::Unreadable) => Some(EventFault::Unreadable),
			| Err(Unread::Damaged) => Some(EventFault::MalformedMapping),
		})
		.await
}

/// Reads an event's stored copy through its short id.
///
/// A mapping that does not read as an event id, or a copy that does not
/// decode, is `Unreadable`; a timeline mapping that does not decode is
/// `Damaged`. A failed read propagates.
async fn lookup(services: &Services, shorteventid: ShortEventId) -> Result<Lookup> {
	let Some(event_id) = fetch(&services.db, EVENT_IDS, &shorteventid.to_be_bytes()).await?
	else {
		return Ok(Err(Unread::Missing));
	};

	let Some(event_id) = parsed(&event_id) else {
		return Ok(Err(Unread::Unreadable));
	};

	services
		.timeline
		.get_checked(event_id)
		.map(|found| match found {
			| Ok(Mapped::Event(stored)) => Ok(Ok(stored)),
			| Ok(Mapped::Damaged) => Ok(Err(Unread::Damaged)),
			| Err(error) if error.is_missing() => Ok(Err(Unread::Missing)),
			| Err(error) => undecodable_as(error, Err(Unread::Unreadable)),
		})
		.await
}

fn parsed(bytes: &[u8]) -> Option<&EventId> { from_utf8(bytes).ok()?.try_into().ok() }

/// Tells whether the stored event is of this cell in this room.
///
/// Types compare parsed, so two spellings of one type agree.
#[implement(Stored)]
fn holds(&self, room_id: &RoomId, kind: &str, state_key: &str) -> bool {
	self.room_id.as_deref() == Some(room_id)
		&& self.state_key.as_deref() == Some(state_key)
		&& self.kind == StateEventType::from(kind)
}
