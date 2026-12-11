//! Helpers the migration's tests share.

use std::fmt::Write;

use ruma::OwnedEventId;
use tuwunel_core::{arrayvec::ArrayString, config::Figment};

// An event id's text: `$e`, a short id of up to 20 digits, then `:x`.
type EventIdText = ArrayString<24>;

/// Builds a fixture config with no admin room.
///
/// The admin room's legacy state would join every census a test takes.
pub(super) fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

pub(super) fn event_id(n: u64) -> OwnedEventId {
	OwnedEventId::try_from(event_id_text(n).as_str()).expect("a valid event id")
}

fn event_id_text(n: u64) -> EventIdText {
	let mut text = EventIdText::new();

	write!(text, "$e{n}:x").expect("the text of any short id's event id fits");

	text
}
