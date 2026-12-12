use axum::extract::State;
use ruma::api::client::room::get_event_by_timestamp::v1;
use tuwunel_core::{Err, Result, utils::result::NotFound};

use crate::router::RumaInline;

/// # `GET /_matrix/client/v1/rooms/{roomId}/timestamp_to_event`
///
/// Get the ID of the event closest to the given timestamp.
pub(crate) async fn get_event_by_timestamp_route(
	State(services): State<crate::State>,
	body: RumaInline<v1::Request>,
) -> Result<v1::Response> {
	let sender_user = body.sender_user();
	let room_id = &body.room_id;

	if !services
		.state_accessor
		.user_can_see_state_events(sender_user, room_id)
		.await
	{
		return Err!(Request(Forbidden("You don't have permission to view this room.")));
	}

	let (origin_server_ts, event_id) = services
		.timeline
		.get_event_id_near_ts_with_fallback(room_id, body.ts, body.dir)
		.await?;

	// The lookup returns only events this server holds, so one missing here was
	// removed since, which leaves the room check above as its only gate.
	if let Some(pdu) = services
		.timeline
		.get_pdu(&event_id)
		.await
		.optional()?
		&& !services
			.state_accessor
			.user_can_see_event(sender_user, &pdu)
			.await
	{
		return Err!(Request(Forbidden("You don't have permission to view this event.")));
	}

	Ok(v1::Response::new(event_id, origin_server_ts))
}
