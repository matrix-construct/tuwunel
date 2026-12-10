use std::borrow::Borrow;

use axum::extract::State;
use futures::{FutureExt, StreamExt, future::join4};
use ruma::{
	CanonicalJsonObject, OwnedEventId, OwnedRoomId, OwnedServerName, OwnedUserId, RoomId,
	ServerName, UserId,
	api::federation::membership::create_join_event,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_api_client::calculate_heroes;
use tuwunel_core::{
	Err, Result, err,
	itertools::Itertools,
	utils::{
		BoolExt,
		future::{BoolExt as _, ReadyBoolExt},
		stream::{BroadbandExt, IterStream, ReadyExt},
	},
	warn,
};
use tuwunel_matrix::{RoomVersionRules, event::gen_event_id_canonical_json, room_version};
use tuwunel_service::Services;

use super::utils::{auth_chain_pdu, require_known_room, state_pdu, walk_auth_chain};
use crate::Ruma;

/// # `PUT /_matrix/federation/v2/send_join/{roomId}/{eventId}`
///
/// Submits a signed join event.
pub(crate) async fn create_join_event_v2_route(
	State(services): State<crate::State>,
	body: Ruma<create_join_event::v2::Request>,
) -> Result<create_join_event::v2::Response> {
	let room_id = &body.room_id;
	let origin = body.origin();
	let members_omitted = body.omit_members;

	if let Some(server) = room_id.server_name()
		&& services
			.config
			.is_forbidden_remote_server_name(server)
	{
		warn!(
			"Server {origin} tried joining {room_id} through us which has a server name that is \
			 globally forbidden. Rejecting.",
		);

		return Err!(Request(Forbidden(warn!(
			"Room ID server name {server} is banned on this homeserver."
		))));
	}

	services.sending.notify_peer_alive(origin).await;

	// Get the servers in the room BEFORE the join
	let servers_in_room = members_omitted
		.then_async(|| {
			services
				.state_cache
				.room_servers(room_id)
				.map(ToOwned::to_owned)
				.collect::<Vec<_>>()
		})
		.await;

	let mut room_state =
		create_join_event(&services, origin, room_id, &body.pdu, members_omitted)
			.boxed() // size firewall
			.await?;

	room_state.members_omitted = members_omitted;
	room_state.servers_in_room =
		servers_in_room.map(|servers| servers.into_iter().map(Into::into).collect());

	Ok(create_join_event::v2::Response { room_state })
}

async fn create_join_event(
	services: &Services,
	origin: &ServerName,
	room_id: &RoomId,
	pdu: &RawJsonValue,
	omit_members: bool,
) -> Result<create_join_event::v2::RoomState> {
	require_known_room(services, room_id, origin).await?;

	// The response carries this snapshot, taken before the join is handled; a
	// retry gets the state now, not the state before its original join.
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.map_err(|e| err!(Request(NotFound(error!("Room has no state: {e}")))))?;

	// We do not add the event_id field to the pdu here because of signature and
	// hashes checks
	let room_version_id = services.state.get_room_version(room_id).await?;

	let Ok((event_id, mut value)) = gen_event_id_canonical_json(pdu, &room_version_id) else {
		// Event could not be converted to canonical json
		return Err!(Request(BadJson("Could not convert event to canonical json.")));
	};

	let (content, joining_user) =
		validate_join_event_shape(services, &value, origin, room_id).await?;

	let room_version_rules = room_version::rules(&room_version_id)?;

	if let Some(authorising_user) = content.join_authorized_via_users_server {
		validate_restricted_join(
			services,
			&authorising_user,
			&joining_user,
			room_id,
			&room_version_rules,
		)
		.await?;
	}

	services
		.server_keys
		.hash_and_sign_event(&mut value, &room_version_id)
		.map_err(|e| err!(Request(InvalidParam(warn!("Failed to sign send_join event: {e}")))))?;

	let origin: OwnedServerName = serde_json::from_value(
		value
			.get("origin")
			.ok_or_else(|| err!(Request(BadJson("Event does not have an origin server name."))))?
			.clone()
			.into(),
	)
	.map_err(|e| err!(Request(BadJson("Event has an invalid origin server name: {e}"))))?;

	// MSC3943: Only include heroes when the room has no name and no
	// canonical alias (matching Synapse's behavior in PR #14442).
	let heroes = omit_members
		.then_async(|| {
			let has_name = services.state_accessor.state_contains(
				shortstatehash,
				&StateEventType::RoomName,
				"",
			);

			let has_alias = services.state_accessor.state_contains(
				shortstatehash,
				&StateEventType::RoomCanonicalAlias,
				"",
			);

			has_name
				.is_false()
				.and(has_alias.is_false())
				.then(|_| calculate_heroes(services, room_id, &joining_user))
		})
		.await
		.unwrap_or_default();

	// Prestart state gather here since it doesn't involve the new join event.
	let state_ids = if omit_members {
		services
			.state_accessor
			.state_full_event_ids_omitting_members(shortstatehash, |user_id| {
				omits_member(user_id, &joining_user, &heroes)
			})
			.left_stream()
	} else {
		services
			.state_accessor
			.state_full_event_ids(shortstatehash)
			.right_stream()
	}
	.collect::<Vec<_>>();

	let mutex_lock = services
		.event_handler
		.mutex_federation
		.lock(room_id)
		.await;

	let (pdu_id, appended) = services
		.event_handler
		.handle_incoming_pdu(&origin, room_id, &event_id, value.clone(), true)
		.await?
		.ok_or_else(|| err!(Request(Forbidden("Could not accept as timeline event."))))?;

	check_join_result(
		appended,
		services
			.state_cache
			.try_is_joined(&joining_user, room_id),
	)
	.await?;

	drop(mutex_lock);

	// Wait for state gather which the remaining operations depend on.
	let state_ids = state_ids
		.await
		.into_iter()
		.sorted_unstable()
		.collect::<Vec<_>>();

	// MSC3706: Any events returned within state can be omitted from auth_chain.
	let include_auth_event =
		|event_id: &OwnedEventId| !omit_members || state_ids.binary_search(event_id).is_err();

	let auth_heads = state_ids.iter().map(Borrow::borrow);

	let auth_chain = walk_auth_chain(services, room_id, &room_version_id, auth_heads)
		.ready_filter(include_auth_event)
		.broad_filter_map(async |event_id| {
			auth_chain_pdu(services, &event_id, &room_version_id).await
		})
		.collect();

	let state = state_ids
		.iter()
		.stream()
		.broad_filter_map(|event_id| state_pdu(services, event_id, &room_version_id))
		.collect();

	// Join event for new server.
	let event = services
		.federation
		.format_pdu_into(value, Some(&room_version_id))
		.map(Some);

	// Join event revealed to existing servers.
	let broadcast = services
		.obligations
		.schedule_federation(room_id, &event_id, &pdu_id);

	let (auth_chain, state, event, ()) = join4(auth_chain, state, event, broadcast)
		.boxed() // size firewall
		.await;

	Ok(create_join_event::v2::RoomState {
		auth_chain,
		state,
		event,
		..Default::default()
	})
}

async fn validate_join_event_shape(
	services: &Services,
	value: &CanonicalJsonObject,
	origin: &ServerName,
	room_id: &RoomId,
) -> Result<(RoomMemberEventContent, OwnedUserId)> {
	let event_room_id: OwnedRoomId = serde_json::from_value(
		value
			.get("room_id")
			.ok_or_else(|| err!(Request(BadJson("Event missing room_id property."))))?
			.clone()
			.into(),
	)
	.map_err(|e| err!(Request(BadJson(warn!("room_id field is not a valid room ID: {e}")))))?;

	if event_room_id != room_id {
		return Err!(Request(BadJson("Event room_id does not match request path room ID.")));
	}

	let event_type: StateEventType = serde_json::from_value(
		value
			.get("type")
			.ok_or_else(|| err!(Request(BadJson("Event missing type property."))))?
			.clone()
			.into(),
	)
	.map_err(|e| err!(Request(BadJson(warn!("Event has invalid state event type: {e}")))))?;

	if event_type != StateEventType::RoomMember {
		return Err!(Request(BadJson(
			"Not allowed to send non-membership state event to join endpoint."
		)));
	}

	let content: RoomMemberEventContent = serde_json::from_value(
		value
			.get("content")
			.ok_or_else(|| err!(Request(BadJson("Event missing content property"))))?
			.clone()
			.into(),
	)
	.map_err(|e| err!(Request(BadJson(warn!("Event content is empty or invalid: {e}")))))?;

	if content.membership != MembershipState::Join {
		return Err!(Request(BadJson(
			"Not allowed to send a non-join membership event to join endpoint."
		)));
	}

	// ACL check sender user server name
	let sender: OwnedUserId = serde_json::from_value(
		value
			.get("sender")
			.ok_or_else(|| err!(Request(BadJson("Event missing sender property."))))?
			.clone()
			.into(),
	)
	.map_err(|e| err!(Request(BadJson(warn!("sender property is not a valid user ID: {e}")))))?;

	services
		.event_handler
		.acl_check(sender.server_name(), room_id)
		.await?;

	// check if origin server is trying to send for another server
	if sender.server_name() != origin {
		return Err!(Request(Forbidden("Not allowed to join on behalf of another server.")));
	}

	let joining_user: OwnedUserId = serde_json::from_value(
		value
			.get("state_key")
			.ok_or_else(|| err!(Request(BadJson("Event missing state_key property."))))?
			.clone()
			.into(),
	)
	.map_err(|e| err!(Request(BadJson(warn!("State key is not a valid user ID: {e}")))))?;

	if joining_user != sender {
		return Err!(Request(BadJson("State key does not match sender user.")));
	}

	Ok((content, joining_user))
}

async fn validate_restricted_join(
	services: &Services,
	authorising_user: &UserId,
	joining_user: &UserId,
	room_id: &RoomId,
	room_version_rules: &RoomVersionRules,
) -> Result {
	if !room_version_rules
		.authorization
		.restricted_join_rule
	{
		return Err!(Request(InvalidParam(
			"Room version does not support restricted rooms but \
			 join_authorised_via_users_server ({authorising_user}) was found in the event."
		)));
	}

	if !services.globals.user_is_local(authorising_user) {
		return Err!(Request(InvalidParam(
			"Cannot authorise membership event through {authorising_user} as they do not belong \
			 to this homeserver"
		)));
	}

	if !services
		.state_cache
		.is_joined(authorising_user, room_id)
		.await
	{
		return Err!(Request(InvalidParam(
			"Authorising user {authorising_user} is not in the room you are trying to join, \
			 they cannot authorise your join."
		)));
	}

	if !super::user_can_perform_restricted_join(
		services,
		joining_user,
		room_id,
		room_version_rules,
	)
	.await?
	{
		return Err!(Request(UnableToAuthorizeJoin(
			"Joining user did not pass restricted room's rules."
		)));
	}

	Ok(())
}

/// Reports whether MSC3706 leaves a member's state event out of a partial-state
/// join.
///
/// The joining user and the room's heroes keep theirs.
fn omits_member(user_id: &UserId, joining_user: &UserId, heroes: &[OwnedUserId]) -> bool {
	user_id != joining_user && !heroes.iter().any(|hero| hero == user_id)
}

/// Refuses a retried join whose user is no longer joined.
///
/// A new join has already been authorized, so only a retry awaits the
/// membership read.
async fn check_join_result(appended: bool, joined: impl Future<Output = Result<bool>>) -> Result {
	if !appended && !joined.await? {
		return Err!(Request(Forbidden("The user of this join event is no longer joined.")));
	}

	Ok(())
}

#[cfg(test)]
mod tests {
	use std::future::ready;

	use ruma::{api::error::ErrorKind, user_id};
	use tuwunel_core::{Err, Error, Result};

	use super::{check_join_result, omits_member};

	#[test]
	fn msc3706_keeps_the_joiner_and_heroes() {
		let joiner = user_id!("@joiner:example.com");
		let hero = user_id!("@hero:example.com");
		let heroes = [hero.to_owned()];

		assert!(!omits_member(joiner, joiner, &heroes), "the joining user's event is omitted");
		assert!(!omits_member(hero, joiner, &heroes), "a hero's event is omitted");
		assert!(
			omits_member(user_id!("@other:example.com"), joiner, &heroes),
			"another member's event is kept"
		);
	}

	#[tokio::test]
	async fn only_join_retries_require_current_membership() -> Result {
		check_join_result(true, async { panic!("a new join needs no second lookup") }).await?;
		check_join_result(false, ready(Ok(true))).await?;
		let refusal = check_join_result(false, ready(Ok(false)))
			.await
			.expect_err("a retry requires current membership");

		assert_eq!(refusal.kind(), ErrorKind::Forbidden);

		let failure = check_join_result(false, ready(Err!(Database("membership read failed"))))
			.await
			.expect_err("a failed membership read refuses the retry");

		assert!(matches!(failure, Error::Database(_)), "{failure}");
		Ok(())
	}
}
