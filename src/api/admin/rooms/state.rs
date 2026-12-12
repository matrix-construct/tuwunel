use axum::extract::State;
use futures::{StreamExt, TryStreamExt};
use ruma::events::StateEventType;
use synapse_admin_api::rooms::admin_state::v1::{Request, Response};
use tuwunel_api_client::with_membership;
use tuwunel_core::{Result, utils::stream::TryBroadbandExt};
use tuwunel_matrix::Event;

use crate::{Ruma, require_admin};

/// # `GET /_synapse/admin/v1/rooms/{room_id}/state`
///
/// Returns the room's current state, optionally filtered to a single event
/// type, bypassing the visibility gate the client-server state endpoint
/// applies.
pub(crate) async fn admin_room_state_route(
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<Response> {
	let requester = body.requester();
	let sender_user = requester.user_id;

	require_admin(&services, sender_user).await?;

	let encrypted = services
		.state_accessor
		.is_encrypted_room(&body.room_id)
		.await;

	let event_type = body
		.event_type
		.as_deref()
		.map(StateEventType::from);

	let pdus = match &event_type {
		| Some(event_type) => services
			.state_accessor
			.room_state_type_pdus(&body.room_id, event_type)
			.map_ok(Event::into_pdu)
			.left_stream(),

		| None => services
			.state_accessor
			.room_state_full_pdus(&body.room_id)
			.map_ok(Event::into_pdu)
			.right_stream(),
	};

	let state = pdus
		.map_ok(|pdu| pdu.without_private_unless_sender(Some(requester)))
		.broad_and_then(async |pdu| {
			Ok(with_membership(&services, pdu, sender_user, encrypted).await)
		})
		.map_ok(Event::into_format)
		.try_collect()
		.await?;

	Ok(Response { state })
}
