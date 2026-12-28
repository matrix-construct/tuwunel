use axum::extract::State;
use ruma::{
	api::client::membership::invite_user::{
		self,
		v3::{InvitationRecipient, InviteUserId},
	},
	events::room::member::MembershipState,
};
use tuwunel_core::{Err, Result};

use super::banned_room_check;
use crate::{ClientIp, Ruma, utils::invite_check};

/// # `POST /_matrix/client/r0/rooms/{roomId}/invite`
///
/// Tries to send an invite event into the room.
#[tracing::instrument(skip_all, fields(%client), name = "invite")]
pub(crate) async fn invite_user_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<invite_user::v3::Request>,
) -> Result<invite_user::v3::Response> {
	let sender_user = body.sender_user();

	let room_id = &body.room_id;

	invite_check(&services, sender_user, Some(room_id)).await?;

	banned_room_check(&services, sender_user, room_id, None, client).await?;

	let InvitationRecipient::UserId(InviteUserId { user_id, reason }) = &body.recipient else {
		return Err!(Request(ThreepidDenied("Third party identifiers are not implemented")));
	};

	if services
		.state_accessor
		.get_member(room_id, user_id)
		.await
		.is_ok_and(|member| member.membership == MembershipState::Ban)
	{
		return Err!(Request(Forbidden("User is banned from this room.")));
	}

	services
		.membership
		.invite(sender_user, user_id, room_id, reason.as_ref(), false)
		.await?;

	Ok(invite_user::v3::Response {})
}
