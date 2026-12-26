use axum::extract::State;
use futures::FutureExt;
use ruma::api::client::membership::leave_room::v3::{Request, Response};
use tuwunel_core::Result;

use crate::{Ruma, notice::check_notice_rejection};

/// Leaves a room through `POST /_matrix/client/v3/rooms/{roomId}/leave`.
///
/// Server-notice invitations cannot be rejected, but joined recipients can leave.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn leave_room_route(
	State(services): State<crate::State>,
	Ruma { body, sender_user, .. }: Ruma<Request>,
) -> Result<Response> {
	let state_lock = services.state.mutex.lock(&body.room_id).await;
	let sender = sender_user
		.as_deref()
		.expect("user must be authenticated for this handler");

	check_notice_rejection(&services, sender, &body.room_id).await?;

	if services.config.rooms.delete_after_leave {
		services
			.delete
			.leave_and_delete_if_last(sender, &body.room_id, body.reason, state_lock)
			.boxed() // cold arm
			.await?;
	} else {
		services
			.membership
			.leave(sender, &body.room_id, body.reason, false, &state_lock)
			.await?;
	}

	Ok(Response {})
}
