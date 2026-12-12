//! Membership events in the form a peer submits to a federation membership route.
//!
//! Only test binaries declaring this module by path compile it.
//! Each declares `sign` beside it, which this module imports.

use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Result,
	ruma::{
		OwnedEventId, RoomId, UserId,
		events::room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::sign::sign;

/// A membership event signed by the server, in the form a peer submits it.
///
/// The join, leave and knock routes take the ID in their path and the PDU as
/// their body.
pub(crate) struct Prepared {
	/// The event's ID, which the submitted form leaves out.
	pub(crate) event_id: OwnedEventId,

	/// The event as a membership route receives it.
	pub(crate) pdu: Box<RawJsonValue>,
}

/// Build and sign a local user's membership event without appending it.
///
/// The room's current state authorises the event, and the result is what a
/// peer would submit for its user through a membership route.
pub(crate) async fn prepare(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	membership: MembershipState,
) -> Result<Prepared> {
	let room_version = services.state.get_room_version(room_id).await?;
	let content = RoomMemberEventContent::new(membership);
	let builder = PduBuilder::state(user_id.to_string(), &content);
	let (event, json) = sign(services, user_id, room_id, builder).await?;

	let pdu = services
		.federation
		.format_pdu_into(json, Some(&room_version))
		.await;

	Ok(Prepared { event_id: event.event_id, pdu })
}
