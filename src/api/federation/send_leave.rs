use axum::extract::State;
use ruma::{
	api::federation::membership::create_leave_event, events::room::member::MembershipState,
};
use tuwunel_core::{Result, at, debug_warn, err};
use tuwunel_matrix::event::gen_event_id_canonical_json;

use super::utils::{require_known_room, submitted_membership};
use crate::Ruma;

/// # `PUT /_matrix/federation/v2/send_leave/{roomId}/{eventId}`
///
/// Submits a signed leave event.
pub(crate) async fn create_leave_event_v2_route(
	State(services): State<crate::State>,
	body: Ruma<create_leave_event::v2::Request>,
) -> Result<create_leave_event::v2::Response> {
	let room_id = &body.room_id;
	let origin = body.origin();

	services.sending.notify_peer_alive(origin).await;

	require_known_room(&services, room_id, origin).await?;

	// We do not add the event_id field to the pdu here because of signature and
	// hashes checks
	let room_version_id = services.state.get_room_version(room_id).await?;
	let (event_id, value) = gen_event_id_canonical_json(&body.pdu, &room_version_id)
		.inspect_err(|error| {
			debug_warn!(
				%origin,
				%room_id,
				requested_event_id = %body.event_id,
				%error,
				"Could not read the remote leave event"
			);
		})
		.map_err(|_| err!(Request(BadJson("Could not convert event to canonical json."))))?;

	submitted_membership(&body.pdu, origin, room_id, &MembershipState::Leave)?;

	let mutex_lock = services
		.event_handler
		.mutex_federation
		.lock(room_id)
		.await;

	let pdu_id = services
		.event_handler
		.handle_incoming_pdu(origin, room_id, &event_id, value, true)
		.await?
		.map(at!(0))
		.ok_or_else(|| err!(Request(Forbidden("Could not accept as timeline event."))))?;

	drop(mutex_lock);

	services
		.obligations
		.schedule_federation(room_id, &event_id, &pdu_id)
		.await?;

	Ok(create_leave_event::v2::Response::new())
}
