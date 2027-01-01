//! Writes legacy state rows as a release before the state manifold wrote them,
//! byte for byte, with no service in between.
//!
//! Each column is named here rather than taken from the reader under test, so a
//! fixture states the legacy layout on its own.

#[cfg(test)]
mod tests;

use std::{
	collections::BTreeSet,
	iter::{empty, repeat_with},
};

use ruma::{EventId, RoomId};
use serde_json::Value as JsonValue;
use tuwunel_core::Result;
use tuwunel_database::{Cbor, Database, Json, serialize_to_vec};
use tuwunel_matrix::{PduCount, PduId, RawPduId};

use crate::{
	Services,
	integrity::short_ids::state::ShortStateKey,
	rooms::short::{ShortEventId, ShortRoomId, ShortStateHash},
	sync::{Connection, Room},
};

const STATEDIFF: &str = "shortstatehash_statediff";
const SHORTSTATEKEY: &str = "shortstatekey_statekey";
const STATEKEY: &str = "statekey_shortstatekey";
const DIGESTS: &str = "statehash_shortstatehash";
const POINTERS: &str = "roomid_shortstatehash";
const EVENT_ROWS: &str = "shorteventid_shortstatehash";
const MEMOS: &str = "eventid_resolvedstate";
const CONNECTIONS: &str = "userdeviceconnid_conn";
const SHORTROOMIDS: &str = "roomid_shortroomid";
const EVENT_IDS: &str = "shorteventid_eventid";
const SHORT_EVENT_IDS: &str = "eventid_shorteventid";
const PDU_IDS: &str = "eventid_pduid";
const PDUS: &str = "pduid_pdu";
const OUTLIERS: &str = "eventid_outlierpdu";

/// A snapshot's full state, each entry a short state key and its event.
///
/// The set's order, by short key and then event, is the one a layer lists its
/// entries in.
pub(crate) type Entries = BTreeSet<(ShortStateKey, ShortEventId)>;

/// Interns a cell under `short` in both dictionaries.
pub(crate) fn state_key(db: &Database, short: ShortStateKey, kind: &str, state_key: &str) {
	let cell = (kind, state_key);

	db[SHORTSTATEKEY].put(short, cell);
	db[STATEKEY].put(cell, short);
}

/// Writes a snapshot as its difference from a parent's full state, or whole as
/// a root.
///
/// A child adds the entries its state holds beyond the parent's and removes the
/// parent's entries its state lacks, so it reads back as `state`.
pub(crate) fn snapshot(
	db: &Database,
	handle: ShortStateHash,
	parent: Option<(ShortStateHash, &Entries)>,
	state: &Entries,
) {
	match parent {
		| None => layer(db, handle, None, state.iter(), empty()),
		| Some((parent, base)) =>
			layer(db, handle, Some(parent), state.difference(base), base.difference(state)),
	}
}

/// Writes one layer: its parent, the entries it adds, then those it removes.
///
/// The removed run follows an all-zero separator, written only when the layer
/// removes anything.
pub(crate) fn blob(
	db: &Database,
	handle: ShortStateHash,
	parent: Option<ShortStateHash>,
	added: &Entries,
	removed: &Entries,
) {
	layer(db, handle, parent, added.iter(), removed.iter());
}

// Both entry iterators yield their entries in set order.
fn layer<'a>(
	db: &Database,
	handle: ShortStateHash,
	parent: Option<ShortStateHash>,
	added: impl Iterator<Item = &'a (ShortStateKey, ShortEventId)>,
	removed: impl Iterator<Item = &'a (ShortStateKey, ShortEventId)>,
) {
	let removed = removed.enumerate().flat_map(|(index, removed)| {
		let separator = index.eq(&0).then_some([0_u8; 8]);

		separator
			.into_iter()
			.flatten()
			.chain(entry(removed))
	});

	let value: Vec<u8> = parent
		.unwrap_or(0)
		.to_be_bytes()
		.into_iter()
		.chain(added.flat_map(entry))
		.chain(removed)
		.collect();

	db[STATEDIFF].insert(&handle.to_be_bytes(), value);
}

/// Files a snapshot under the digest of its full state.
pub(crate) fn digest(db: &Database, digest: &[u8], handle: ShortStateHash) {
	db[DIGESTS].insert(digest, handle.to_be_bytes());
}

/// Points a room at its current snapshot.
pub(crate) fn pointer(db: &Database, room_id: &RoomId, handle: ShortStateHash) {
	db[POINTERS].insert(room_id, handle.to_be_bytes());
}

/// Records the snapshot before an event.
///
/// The row is the snapshot's 8-byte handle alone, naming no state after the
/// event, as releases before the state manifold wrote it.
pub(crate) fn event_row(db: &Database, shorteventid: ShortEventId, handle: ShortStateHash) {
	db[EVENT_ROWS].insert(&shorteventid.to_be_bytes(), handle.to_be_bytes());
}

/// Records the state resolved for an event before it is accepted.
pub(crate) fn memo(db: &Database, event_id: &EventId, handle: ShortStateHash) {
	db[MEMOS].insert(event_id, handle.to_be_bytes());
}

/// Stores a sync connection under `key` holding each room at its snapshot.
///
/// A room handle of 0 records that the connection holds no snapshot for that
/// room.
pub(crate) fn connection<'a, Rooms>(db: &Database, key: &[u8], rooms: Rooms) -> Result
where
	Rooms: IntoIterator<Item = (&'a RoomId, ShortStateHash)>,
{
	let rooms = rooms
		.into_iter()
		.map(|(room_id, shortstatehash)| {
			(room_id.to_owned(), Room { shortstatehash, ..Default::default() })
		})
		.collect();

	let value = serialize_to_vec(Cbor(Connection { rooms, ..Default::default() }))?;

	db[CONNECTIONS].insert(key, value);

	Ok(())
}

/// Gives a room its short id.
pub(crate) fn shortroomid(db: &Database, room_id: &RoomId, short: ShortRoomId) {
	db[SHORTROOMIDS].insert(room_id, short.to_be_bytes());
}

/// Stores an event and its short id: in the timeline at `(shortroomid, count)`,
/// else as an outlier.
pub(crate) fn event(
	db: &Database,
	shorteventid: ShortEventId,
	event_id: &EventId,
	pdu: &JsonValue,
	at: Option<(ShortRoomId, u64)>,
) {
	db[EVENT_IDS].insert(&shorteventid.to_be_bytes(), event_id);
	db[SHORT_EVENT_IDS].insert(event_id, shorteventid.to_be_bytes());

	match at {
		| None => db[OUTLIERS].raw_put(event_id, Json(pdu)),
		| Some((shortroomid, count)) => {
			let pdu_id: RawPduId = PduId {
				shortroomid,
				count: PduCount::Normal(count),
			}
			.into();

			db[PDU_IDS].insert(event_id, pdu_id.as_bytes());
			db[PDUS].raw_put(pdu_id, Json(pdu));
		},
	}
}

/// Draws and drops global counts until the counter passes `past`, as on a
/// store whose every handle and short id came from it.
pub(crate) fn advance(services: &Services, past: u64) {
	repeat_with(|| services.globals.next_count())
		.take_while(|count| **count <= past)
		.for_each(drop);
}

fn entry(&(short, event): &(ShortStateKey, ShortEventId)) -> impl Iterator<Item = u8> {
	short
		.to_be_bytes()
		.into_iter()
		.chain(event.to_be_bytes())
}
