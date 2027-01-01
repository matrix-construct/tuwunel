use axum::extract::State;
use futures::{
	FutureExt, StreamExt,
	future::{join, join4},
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedUserId, RoomId, RoomVersionId, ServerName,
	UserId,
	api::federation::membership::create_join_event,
	events::{StateEventType, room::member::MembershipState},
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
use tuwunel_service::{Services, membership::is_member_event, rooms::short::ShortStateHash};

use super::utils::{
	auth_chain_pdu, check_origin_field, joins_by_condition, require_known_room, state_pdu,
	submitted_membership, walk_state_auth_chain,
};
use crate::Ruma;

/// A join submitted under an event ID this server already holds.
///
/// The row the ID finds need not be the submitted event, so it is checked before
/// it is served.
struct Retry<'a> {
	room_id: &'a RoomId,
	joining_user: &'a UserId,
	event_id: &'a EventId,

	/// The timeline row the event ID finds.
	pdu_id: &'a RawPduId,
	room_version: &'a RoomVersionId,

	/// The room's state as the retry finds it.
	snapshot: ShortStateHash,

	/// The event as the retry sends it.
	submitted: CanonicalJsonObject,
}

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
		submitted_membership(pdu, origin, room_id, &MembershipState::Join)?;

	check_origin_field(&value)?;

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
		let retry = Retry {
			room_id,
			joining_user: &joining_user,
			event_id: &event_id,
			pdu_id: &pdu_id,
			room_version: &room_version_id,
			snapshot: shortstatehash,
			submitted: value,
		};

		stored_join(services, retry).await?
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

	let omits = |user_id: &UserId| omits_member(user_id, &joining_user, &heroes);

	// An event whose state key cannot be read is kept.
	let state_ids = if omit_members {
		services
			.state_accessor
			.state_full_event_ids_omitting_members(shortstatehash, omits)
			.left_stream()
	} else {
		services
			.state_accessor
			.state_full_event_ids(shortstatehash)
			.right_stream()
	}
	.collect()
	.map(|ids: Vec<_>| {
		ids.into_iter()
			.sorted_unstable()
			.collect::<Vec<_>>()
	})
	.await;

	// MSC3706: Any events returned within state can be omitted from auth_chain.
	let include_auth_event =
		|event_id: &OwnedEventId| !omit_members || state_ids.binary_search(event_id).is_err();

	// The join is walked too: it can cite what the state lacks or leaves out.
	let auth_chain =
		walk_state_auth_chain(services, room_id, &room_version_id, &state_ids, &event_id)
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

/// Reads the join a retry repeats: the state before it, and the event as this
/// server stored it.
///
/// The event is signed again without a new content hash, since one that came
/// through another resident lacks this server's signature. A read or signing that
/// fails leaves the retry's own snapshot or event in its place, so the response
/// still goes out; that event is as it was sent, never signed here. A backfilled
/// join has no recorded state.
///
/// The sender names an event's ID in room versions 1 and 2, so the ID can find
/// another event of the room. Only a join of the same user is served; any other
/// event is refused.
#[tracing::instrument(level = "debug", skip_all)]
async fn stored_join(
	services: &Services,
	Retry {
		room_id,
		joining_user,
		event_id,
		pdu_id,
		room_version,
		snapshot,
		submitted,
	}: Retry<'_>,
) -> Result<(ShortStateHash, CanonicalJsonObject)> {
	let before = services
		.state
		.pdu_shortstatehash(event_id)
		.map(|before| before.unwrap_or(snapshot));

	let stored = services.timeline.get_pdu_json_from_id(pdu_id);

	let (before, stored) = join(before, stored).await;
	let is_join = |event: &CanonicalJsonObject| {
		is_member_event(event, room_id, joining_user, &MembershipState::Join)
	};

	if stored
		.as_ref()
		.is_ok_and(|stored| !is_join(stored))
	{
		return Err!(Request(InvalidParam("The event is not this user's join.")));
	}

	let event = stored
		.and_then(|stored| signed(services, stored, room_version))
		.unwrap_or(submitted);

	Ok((before, event))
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
