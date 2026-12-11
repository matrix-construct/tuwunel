//! Helpers the migration's tests share.

use std::fmt::Write;

use ruma::{OwnedEventId, RoomId};
use serde_json::json;
use tuwunel_core::{arrayvec::ArrayString, config::Figment};
use tuwunel_database::Database;

use super::legacy::encode::event;

// A cell's type and state key.
pub(super) type Cell = (&'static str, &'static str);

// An event id's text: `$e`, a short id of up to 20 digits, then `:x`.
type EventIdText = ArrayString<24>;

// Stored order is `C`, `B`, `A`: a type sorts after its extensions, an empty state key last.
pub(super) const A: Cell = ("m.room.member", "");
pub(super) const B: Cell = ("m.room.member", "a");
pub(super) const C: Cell = ("m.room.member_x", "a");

// The create event's cell, under the short state key every fixture gives it.
pub(super) const CREATE: (u64, Cell) = (1, ("m.room.create", ""));

/// Builds a fixture config with no admin room.
///
/// The admin room's legacy state would join every census a test takes.
pub(super) fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

/// Stores an event of a room's cell as an outlier, under its short id.
///
/// `n` is both the event's short id and the number its event id is made from.
pub(super) fn stored(db: &Database, room_id: &RoomId, n: u64, (kind, key): Cell) {
	let event_id = event_id(n);
	let pdu = json!({
		"event_id": event_id,
		"room_id": room_id,
		"type": kind,
		"state_key": key,
	});

	event(db, n, &event_id, &pdu, None);
}

pub(super) fn event_id(n: u64) -> OwnedEventId {
	OwnedEventId::try_from(event_id_text(n).as_str()).expect("a valid event id")
}

fn event_id_text(n: u64) -> EventIdText {
	let mut text = EventIdText::new();

	write!(text, "$e{n}:x").expect("the text of any short id's event id fits");

	text
}
