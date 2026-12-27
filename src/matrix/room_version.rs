//! Room-version identifiers and rule lookup.
//!
//! The module re-exports Ruma's room-version types and resolves the rules for
//! supported versions. It also extracts versions from room creation events.

use ruma::RoomVersionId;
pub use ruma::{RoomVersionId as RoomVersion, room_version_rules::RoomVersionRules};
use serde::Deserialize;
use tuwunel_core::{Result, err};

use crate::Event;

/// The part of a creation event's content that names the room's version.
///
/// The version decides which of the other fields count and what they may hold,
/// so none of them is read with it.
#[derive(Debug, Deserialize)]
pub struct CreateContent {
	/// The declared version, or version 1 when the content names none.
	#[serde(default = "unnamed_version")]
	pub room_version: RoomVersionId,
}

/// Resolves the rule set for a supported room version.
///
/// Known versions return Ruma's complete authorization, redaction, and
/// event-format rules. Custom or unsupported identifiers produce an
/// unsupported-version result.
pub fn rules(room_version_id: &RoomVersionId) -> Result<RoomVersionRules> {
	room_version_id.rules().ok_or_else(|| {
		err!(Request(UnsupportedRoomVersion(
			"Unknown or unsupported room version {room_version_id:?}.",
		)))
	})
}

/// Extracts the room version declared by a room creation event.
///
/// Only the version is read from the content. The returned identifier is owned
/// independently of the event.
pub fn from_create_event<Pdu: Event>(create_event: &Pdu) -> Result<RoomVersionId> {
	create_event
		.get_content()
		.map(|CreateContent { room_version }| room_version)
}

fn unnamed_version() -> RoomVersionId { RoomVersionId::V1 }
