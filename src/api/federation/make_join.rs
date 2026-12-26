use axum::extract::State;
use futures::{StreamExt, TryFutureExt, pin_mut};
use ruma::{
	OwnedUserId, RoomId, UserId,
	api::{
		error::{ErrorKind, IncompatibleRoomVersionErrorData},
		federation::membership::prepare_join_event,
	},
	events::room::member::{MembershipState, RoomMemberEventContent},
};
use tuwunel_core::{Err, Error, Result, err, utils::BoolExt};
use tuwunel_matrix::{pdu::PduBuilder, room_version};
use tuwunel_service::{Services, rooms::state::RoomMutexGuard};

use super::utils::{joins_by_condition, lock_known_room, require_known_room, unsigned_template};
use crate::RumaInline;

/// # `GET /_matrix/federation/v1/make_join/{roomId}/{userId}`
///
/// Creates a join template.
pub(crate) async fn create_join_event_template_route(
	State(services): State<crate::State>,
	body: RumaInline<prepare_join_event::v1::Request>,
) -> Result<prepare_join_event::v1::Response> {
	require_known_room(&services, &body.room_id, body.origin()).await?;

	// A template would build on the room as it was when this server left it.
	if !services.state_cache.resident(&body.room_id).await {
		return Err!(Request(NotFound("This server is no longer in the room.")));
	}

	if body.user_id.server_name() != body.origin() {
		return Err!(Request(BadJson("Not allowed to join on behalf of another server/user.")));
	}

	if let Some(server) = body.room_id.server_name()
		&& services
			.config
			.is_forbidden_remote_server_name(server)
	{
		return Err!(Request(Forbidden(warn!(
			"Room ID server name {server} is banned on this homeserver."
		))));
	}

	let room_version_id = services
		.state
		.get_room_version(&body.room_id)
		.await?;

	if !body.ver.contains(&room_version_id) {
		return Err(Error::BadRequest(
			ErrorKind::IncompatibleRoomVersion(IncompatibleRoomVersionErrorData::new(
				room_version_id,
			)),
			"Room version not supported.",
		));
	}

	let room_version_rules = room_version::rules(&room_version_id)?;

	services
		.antispam
		.accept_make_join(&body.user_id, &body.room_id)
		.await?;

	let state_lock = lock_known_room(&services, &body.room_id).await?;

	// The auth rules admit a member or an invited user without an authorising one.
	let admitted = services
		.state_cache
		.try_is_joined(&body.user_id, &body.room_id)
		.await?
		|| services
			.state_cache
			.try_is_invited(&body.user_id, &body.room_id)
			.await?;

	let needs_authoriser = !admitted
		&& joins_by_condition(&services, &body.user_id, &body.room_id, &room_version_rules)
			.await?;

	let join_authorized_via_users_server = needs_authoriser
		.then_async(|| authorising_user(&services, &body.room_id, &body.user_id, &state_lock))
		.await
		.transpose()?;

	let pdu_json = services
		.timeline
		.create_hash_and_sign_event(
			PduBuilder::state(body.user_id.to_string(), &RoomMemberEventContent {
				join_authorized_via_users_server,
				..RoomMemberEventContent::new(MembershipState::Join)
			}),
			&body.user_id,
			&body.room_id,
			&state_lock,
		)
		.map_ok(|(_, event)| unsigned_template(event))
		.await?;

	drop(state_lock);

	Ok(prepare_join_event::v1::Response {
		room_version: Some(room_version_id.clone()),
		event: services
			.federation
			.format_pdu_into(pdu_json, Some(&room_version_id))
			.await,
	})
}

/// Finds a user of this server who may invite the joining user.
///
/// The join names them, and this server's signature on it then speaks for them.
#[tracing::instrument(level = "debug", skip(services, state_lock))]
async fn authorising_user(
	services: &Services,
	room_id: &RoomId,
	joining_user: &UserId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedUserId> {
	let users = services
		.state_cache
		.local_users_in_room(room_id)
		.filter(|user| {
			services
				.state_accessor
				.user_can_invite(room_id, user, joining_user, state_lock)
		})
		.map(ToOwned::to_owned);

	pin_mut!(users);
	users.next().await.ok_or_else(|| {
		err!(Request(UnableToGrantJoin(
			"No user on this server is able to assist in joining."
		)))
	})
}
