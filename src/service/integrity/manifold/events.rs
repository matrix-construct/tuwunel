//! Reads the event each state row names, and checks each after-state record
//! against the versions it names.
//!
//! An event is read through its stored copy, and a record's two versions
//! through the manifold's own reads.

use futures::{
	StreamExt, TryFutureExt, TryStreamExt,
	future::{ready, try_join},
};
use ruma::{OwnedRoomId, RoomId, events::StateEventType};
use serde::Deserialize;
use tuwunel_core::{
	Result, implement,
	smallvec::SmallVec,
	utils::{
		BoolExt, TryReadyExt, future::OptionFutureExt, stream::TryWidebandExt, u64_from_bytes,
	},
};
use tuwunel_matrix::{ShortEventId, StateKey};

use super::{
	EventFault, Finding, RecordFault, recorded,
	rows::Rows,
	undecodable,
	versions::{Held, Versions},
};
use crate::{
	Services,
	integrity::{ScanExt, Summary},
	rooms::{manifold::Version, state::event_row::State, timeline::Unread},
};

pub(super) const EVENT_ROWS: &str = "shorteventid_shortstatehash";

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

type Lookup = Result<Stored, Unread>;

// An event row the record check reads: its event with its before and after
// states, or its key when the row does not decode.
type Entry = Result<(ShortEventId, Recorded), RowKey>;

// An event row's key, eight bytes when only its value is damaged.
type RowKey = SmallVec<[u8; 8]>;

// A record's before-state and after-state.
type Recorded = (u64, u64);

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
	services
		.timeline
		.get_checked_short(shorteventid)
		.map_ok(|lookup: Lookup| match lookup {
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

/// Checks every after-state record against its event, recording each event
/// row that does not decode.
///
/// A row recording no after-state is skipped, and so is a record whose event is
/// not stored, or whose states a purge of its room deleted. A record whose
/// versions' meta rows do not decode, or whose room holds a row that does not
/// decode, is skipped too: that row was reported once already.
pub(super) async fn records(
	services: &Services,
	versions: &Versions,
	rows: &Rows,
	summary: Summary,
	limit: usize,
) -> Result<Summary> {
	services.db[EVENT_ROWS]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_filter_map(|(key, value)| Ok(entry(key, value)))
		.wide_and_then(|entry| checked(services, versions, rows, entry))
		.ready_try_fold(summary, |summary, finding| Ok(recorded(summary, finding, limit)))
		.await
}

fn entry(key: &[u8], value: &[u8]) -> Option<Entry> {
	let row = u64_from_bytes(key)
		.ok()
		.zip(State::decode(value).ok());

	let Some((shorteventid, State { before, after })) = row else {
		return Some(Err(RowKey::from_slice(key)));
	};

	after.map(|after| Ok((shorteventid, (before, after))))
}

async fn checked(
	services: &Services,
	versions: &Versions,
	rows: &Rows,
	entry: Entry,
) -> Result<Option<Finding>> {
	let (shorteventid, recorded) = match entry {
		| Err(key) => return Ok(Some(undecodable(EVENT_ROWS, &key))),
		| Ok(entry) => entry,
	};

	record(services, versions, rows, shorteventid, recorded)
		.map_ok(|fault| fault.map(|fault| Finding::Record { shorteventid, fault }))
		.await
}

/// Checks an after-state record against its stored event.
///
/// The record's versions must be of the event's room, the after-state must hold
/// the event in the event's cell, and no other cell may differ between the
/// two. An event with no state key changes no cell.
///
/// A purge deletes a room's versions and leaves the rows of the outliers the
/// timeline never held, such as a soft-failed event's. So a record whose two
/// states are absent is a fault only when one of them is not older than the
/// room's oldest version.
async fn record(
	services: &Services,
	versions: &Versions,
	rows: &Rows,
	shorteventid: ShortEventId,
	(before, after): Recorded,
) -> Result<Option<RecordFault>> {
	let Ok(stored): Lookup = services
		.timeline
		.get_checked_short(shorteventid)
		.await?
	else {
		return Ok(None);
	};

	let room_id = stored.room_id.as_deref();
	let purged = || room_id.is_some_and(|room_id| versions.predates(before.max(after), room_id));
	let (room_before, room_after) = match (versions.get(before), versions.get(after)) {
		| (Held::Room(room_before), Held::Room(room_after)) => (room_before, room_after),
		| (Held::Absent, Held::Absent) if purged() => return Ok(None),
		| (Held::Absent, _) | (_, Held::Absent) => return Ok(Some(RecordFault::Unresolved)),
		| _ => return Ok(None),
	};

	if Some(room_before) != room_id || Some(room_after) != room_id {
		return Ok(Some(RecordFault::Mismatch));
	}

	if rows.damaged(room_after) {
		return Ok(None);
	}

	let manifold = &services.manifold;
	let resolved = before
		.eq(&after)
		.then_async(|| {
			manifold
				.resolve(after)
				.map_ok(|version| (version.clone(), version))
		})
		.unwrap_or_else_async(|| try_join(manifold.resolve(before), manifold.resolve(after)))
		.await?;

	let (Some(from), Some(to)) = resolved else {
		return Ok(Some(RecordFault::Unresolved));
	};

	mismatched(services, &stored, shorteventid, &from, &to)
		.map_ok(|mismatched| mismatched.then_some(RecordFault::Mismatch))
		.await
}

/// Tells whether the after-state lacks the event in its cell, or another cell
/// differs between the record's versions.
///
/// Two items of a delta suffice: of any two, one names another cell. Equal
/// versions differ in nothing, and their delta reads no row.
async fn mismatched(
	services: &Services,
	stored: &Stored,
	shorteventid: ShortEventId,
	from: &Version,
	to: &Version,
) -> Result<bool> {
	let manifold = &services.manifold;
	let Some(state_key) = stored.state_key.as_deref() else {
		return manifold
			.delta(from, to)
			.try_any(|_| ready(true))
			.await;
	};

	let event = manifold
		.version_get(to, &stored.kind, state_key)
		.await?;

	if event != Some(shorteventid) {
		return Ok(true);
	}

	manifold
		.delta(from, to)
		.take(2)
		.try_any(|((kind, key), _)| ready(kind != stored.kind || key.as_str() != state_key))
		.await
}

/// Tells whether the stored event is of this cell in this room.
///
/// Types compare parsed, so two spellings of one type agree.
#[implement(Stored)]
fn holds(&self, room_id: &RoomId, kind: &str, state_key: &str) -> bool {
	self.room_id.as_deref() == Some(room_id)
		&& self.state_key.as_deref() == Some(state_key)
		&& self.kind == StateEventType::from(kind)
}
