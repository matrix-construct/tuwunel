use std::borrow::Borrow;

use axum::extract::State;
use futures::{
	FutureExt, StreamExt,
	future::{
		Either::{Left, Right},
		join, join4,
	},
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, RoomVersionId,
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
	result::NotFound,
	utils::{
		BoolExt,
		future::{BoolExt as _, ReadyBoolExt},
		stream::{BroadbandExt, IterStream, ReadyExt},
	},
	warn,
};
use tuwunel_matrix::{
	RoomVersionRules,
	event::gen_event_id_canonical_json,
	pdu::{RawPduId, into_outgoing_federation},
	room_version::rules,
};
use tuwunel_service::{Services, rooms::short::ShortStateHash};

use super::utils::{
	auth_chain_pdu, check_origin_field, joins_by_condition, require_known_room, state_pdu,
	walk_auth_chain, walk_state_auth_chain,
};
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

	// We do not add the event_id field to the pdu here because of signature and
	// hashes checks
	let room_version_id = services.state.get_room_version(room_id).await?;

	let Ok((event_id, mut value)) = gen_event_id_canonical_json(pdu, &room_version_id) else {
		// Event could not be converted to canonical json
		return Err!(Request(BadJson("Could not convert event to canonical json.")));
	};

	let (content, joining_user) =
		validate_join_event_shape(services, &value, origin, room_id).await?;

	let room_version_rules = rules(&room_version_id)?;

	let mutex_lock = services
		.event_handler
		.mutex_federation
		.lock(room_id)
		.await;

	// A new join is answered from this snapshot, taken before it is handled.
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.map_err(|e| err!(Request(NotFound(error!("Room has no state: {e}")))))?;

	// A repeated join is answered from the stored one, which was checked and signed.
	let repeated = services
		.timeline
		.get_pdu_id(&event_id)
		.await
		.present()?
		.is_some();

	if !repeated {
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
			.map_err(|e| {
				err!(Request(InvalidParam(warn!("Failed to sign send_join event: {e}"))))
			})?;
	}

	let (pdu_id, appended) = services
		.event_handler
		.handle_join_pdu(origin, room_id, &event_id, value.clone())
		.await?
		.ok_or_else(|| err!(Request(Forbidden("Could not accept as timeline event."))))?;

	let joined = services
		.state_cache
		.try_is_joined(&joining_user, room_id);

	check_join_result(appended, joined).await?;

	drop(mutex_lock);

	let (shortstatehash, value) = if appended {
		(shortstatehash, value)
	} else {
		stored_join(services, &event_id, &pdu_id, &room_version_id, shortstatehash, value).await
	};

	// MSC3943: Only include heroes when the room has no name and no
	// canonical alias (matching Synapse's behavior in PR #14442).
	let has_name =
		services
			.state_accessor
			.state_contains(shortstatehash, &StateEventType::RoomName, "");

	let has_alias = services.state_accessor.state_contains(
		shortstatehash,
		&StateEventType::RoomCanonicalAlias,
		"",
	);

	let needs_heroes = omit_members
		&& has_name
			.is_false()
			.and(has_alias.is_false())
			.await;

	let heroes = needs_heroes
		.then_async(|| calculate_heroes(services, room_id, &joining_user))
		.await
		.unwrap_or_default();

	let state_ids = services
		.state_accessor
		.state_full_ids(shortstatehash)
		.broad_filter_map(async |(ssk, event_id)| {
			// An event whose state key cannot be read is kept.
			if omit_members
				&& let Ok((kind, sk)) = services.short.get_statekey_from_short(ssk).await
				&& kind == StateEventType::RoomMember
				&& let Ok(user_id) = sk.as_str().try_into()
				&& joining_user != user_id
				&& !heroes.contains(&user_id)
			{
				return None;
			}

			Some(event_id)
		})
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.sorted_unstable()
		.collect::<Vec<_>>();

	// MSC3706: Any events returned within state can be omitted from auth_chain.
	let include_auth_event =
		|event_id: &OwnedEventId| !omit_members || state_ids.binary_search(event_id).is_err();

	// A retry's walk starts from the stored join too: the state before it can lack
	// what only the join cites.
	let auth_chain = if appended {
		let heads = state_ids.iter().map(Borrow::borrow);

		Left(walk_auth_chain(services, room_id, &room_version_id, heads))
	} else {
		Right(walk_state_auth_chain(
			services,
			room_id,
			&room_version_id,
			&state_ids,
			&event_id,
		))
	};

	let auth_chain = auth_chain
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

	check_origin_field(value)?;

	Ok((content, joining_user))
}

/// Refuses a join whose authorising user cannot vouch for it.
///
/// This server's signature is the only proof other servers get that a condition
/// was met. Even a joined or invited user has to meet one, since the join can
/// cite the room as it was before that membership.
async fn validate_restricted_join(
	services: &Services,
	authorising_user: &UserId,
	joining_user: &UserId,
	room_id: &RoomId,
	room_version_rules: &RoomVersionRules,
) -> Result {
	if !services.globals.user_is_local(authorising_user) {
		return Err!(Request(InvalidParam(
			"Cannot authorise membership event through {authorising_user} as they do not belong \
			 to this homeserver"
		)));
	}

	if !joins_by_condition(services, joining_user, room_id, room_version_rules).await? {
		return Err!(Request(InvalidParam("The room's join rule takes no authorising user.")));
	}

	let can_invite = services
		.state_cache
		.is_joined(authorising_user, room_id)
		.await
		&& services
			.state_accessor
			.get_power_levels(room_id)
			.await?
			.user_can_invite(authorising_user);

	if !can_invite {
		return Err!(Request(UnableToGrantJoin(
			"{authorising_user} can no longer invite users to the room."
		)));
	}

	Ok(())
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

/// Reads the join a retry repeats: the state before it, and the event as this
/// server stored it.
///
/// The event is signed again without a new content hash, since one that came
/// through another resident lacks this server's signature. A read or signing that
/// fails leaves the retry's own snapshot or event in its place, so the response
/// still goes out; that event is as it was sent, never signed here. A backfilled
/// join has no recorded state.
#[tracing::instrument(level = "debug", skip_all)]
async fn stored_join(
	services: &Services,
	event_id: &EventId,
	pdu_id: &RawPduId,
	room_version: &RoomVersionId,
	snapshot: ShortStateHash,
	submitted: CanonicalJsonObject,
) -> (ShortStateHash, CanonicalJsonObject) {
	let before = services
		.state
		.pdu_shortstatehash(event_id)
		.map(|before| before.unwrap_or(snapshot));

	let stored = services
		.timeline
		.get_pdu_json_from_id(pdu_id)
		.map(|stored| {
			stored
				.and_then(|stored| signed(services, stored, room_version))
				.unwrap_or(submitted)
		});

	join(before, stored).await
}

fn signed(
	services: &Services,
	stored: CanonicalJsonObject,
	room_version: &RoomVersionId,
) -> Result<CanonicalJsonObject> {
	let mut event = into_outgoing_federation(stored, room_version); // sign_event takes &mut

	services
		.server_keys
		.sign_event(&mut event, room_version)?;

	Ok(event)
}

#[cfg(test)]
mod tests {
	use std::future::ready;

	use ruma::api::error::ErrorKind;
	use tuwunel_core::{Err, Error, Result};

	use super::check_join_result;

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
