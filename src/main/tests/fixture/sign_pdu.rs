//! Signed events in the form a peer pushes to the server.
//!
//! Only test binaries declaring this module by path compile it.
//! Each declares `sign` beside it, which this module imports.

use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Result,
	ruma::{OwnedEventId, RoomId, UserId},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::sign::sign;

/// Build an event signed by the server in the federation form a peer pushes.
///
/// The caller decides how to deliver the event to the server. Signing leaves
/// the room's timeline untouched.
pub(crate) async fn sign_pdu(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	builder: PduBuilder,
) -> Result<(OwnedEventId, Box<RawJsonValue>)> {
	let (event, json) = sign(services, user_id, room_id, builder).await?;
	let pdu = services
		.federation
		.format_pdu_into(json, None)
		.await;

	Ok((event.event_id, pdu))
}
