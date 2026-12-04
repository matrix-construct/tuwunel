//! Tests read a room's latest event to tell whether a request appended one.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use tuwunel_core::{
	Result,
	ruma::{OwnedEventId, RoomId},
};
use tuwunel_service::Services;

/// Returns the ID of the room's latest timeline event.
pub(crate) async fn latest(services: &Services, room_id: &RoomId) -> Result<OwnedEventId> {
	services
		.timeline
		.latest_pdu_in_room(room_id)
		.await
		.map(|pdu| pdu.event_id)
}
