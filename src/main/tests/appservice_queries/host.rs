//! The user who invites a bridge's users, and the server they are on.
//!
//! The server also signs the invites it is offered over federation, in place of
//! another server.

use serde_json::{json, value::to_raw_value};
use tuwunel_core::{
	Result, implement,
	ruma::{
		OwnedRoomId, OwnedUserId, RoomId, RoomVersionId, UserId,
		api::federation::membership::{
			RawStrippedState, create_invite::v2::Request as InviteRequest,
		},
		events::{
			StateEventType,
			room::member::{MembershipState, RoomMemberEventContent},
		},
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::Services;

use super::{client::Client, sign_pdu::sign_pdu};

/// A running server and the user who acts on it.
///
/// The user is a local one with a client of their own.
pub(super) struct Host<'a> {
	pub(super) services: &'a Services,
	pub(super) base: &'a str,
	pub(super) client: Client<'a>,
	pub(super) user_id: &'a UserId,
}

#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn public_room(&self) -> Result<OwnedRoomId> {
	self.client
		.create_room(&json!({ "preset": "public_chat" }))
		.await
}

#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn on(&self, room: &RoomId, action: &str, localpart: &str) -> Result {
	self.client
		.act_on(room, action, &self.user(localpart)?)
		.await
}

#[implement(Host, params = "<'_>")]
pub(super) fn user(&self, localpart: &str) -> Result<OwnedUserId> {
	let user_id = UserId::parse_with_server_name(localpart, self.services.globals.server_name())?;

	Ok(user_id)
}

/// An invite this server offers itself, as another server would.
///
/// It is signed now and may be sent after the host has left the room.
#[implement(Host, params = "<'_>")]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn signed_invite(
	&self,
	room: &RoomId,
	localpart: &str,
) -> Result<InviteRequest> {
	let content = RoomMemberEventContent::new(MembershipState::Invite);
	let invite = PduBuilder::state(self.user(localpart)?.to_string(), &content);
	let (event_id, event) = sign_pdu(self.services, self.user_id, room, invite).await?;

	let create = self
		.services
		.state_accessor
		.room_state_get(room, &StateEventType::RoomCreate, "")
		.await?;

	let create = self
		.services
		.timeline
		.get_pdu_json(&create.event_id)
		.await?;

	let create = self
		.services
		.federation
		.format_pdu_into(create, None)
		.await;

	Ok(InviteRequest {
		room_id: room.to_owned(),
		event_id,
		room_version: RoomVersionId::V12,
		event,
		invite_room_state: vec![RawStrippedState::Pdu(to_raw_value(&create)?)],
		via: None,
	})
}
