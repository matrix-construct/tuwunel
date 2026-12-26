use std::{borrow::Borrow, iter::once};

use futures::{
	FutureExt, Stream, StreamExt,
	future::{join, join3, try_join},
};
use itertools::Itertools;
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId, OwnedUserId,
	RoomId, RoomVersionId, ServerName, UserId,
	events::{
		StateEventType,
		room::{
			join_rules::{AllowRule, JoinRule, RoomJoinRulesEventContent},
			member::{MembershipState, RoomMemberEventContent},
		},
	},
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Err, Error, Result, at, err, implement, is_false,
	result::NotFound,
	utils::{
		BoolExt, FutureBoolExt, IterStream, ReadyExt, future::ReadyBoolExt, option::OptionExt,
		stream::BroadbandExt,
	},
	warn,
};
use tuwunel_matrix::{Event, RoomVersionRules};
use tuwunel_service::{
	Services,
	rooms::{short::ShortEventId, state::RoomMutexGuard},
};

type StateAtEvent = (RoomVersionId, Vec<OwnedEventId>);

pub(super) struct AccessCheck<'a> {
	pub(super) services: &'a Services,
	pub(super) origin: &'a ServerName,
	pub(super) room_id: &'a RoomId,
	pub(super) event_id: Option<&'a EventId>,
}

/// How a user stands to one condition of a restricted join rule.
///
/// The order is that of the outcome: one condition met admits the user, and one
/// this server cannot check keeps it from saying that every condition failed.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Standing {
	Fails,
	Unknown,
	Meets,
}

/// The fields of a membership event that decide whether its route takes it.
///
/// The event handler checks everything else.
#[derive(Deserialize)]
struct SubmittedMembership {
	room_id: OwnedRoomId,
	#[serde(rename = "type")]
	event_type: StateEventType,
	content: RoomMemberEventContent,
	sender: OwnedUserId,
	state_key: OwnedUserId,
}

#[implement(AccessCheck, params = "<'_>")]
pub(super) async fn check(&self) -> Result {
	let acl_check = self
		.services
		.event_handler
		.acl_check(self.origin, self.room_id)
		.map(|result| result.is_ok());

	let server_in_room = self
		.services
		.state_cache
		.server_in_room(self.origin, self.room_id);

	let world_readable = self
		.services
		.state_accessor
		.is_world_readable(self.room_id);

	let server_can_see = self.event_id.map_async(|event_id| {
		self.services
			.state_accessor
			.server_can_see_event(self.origin, self.room_id, event_id)
	});

	// The cheap membership probe leads; a hit there elides the other read.
	let room_unreachable = server_in_room
		.is_false()
		.and(world_readable.is_false());

	let (acl_check, room_unreachable, server_can_see) =
		join3(acl_check, room_unreachable, server_can_see).await;

	if !acl_check {
		return Err!(Request(Forbidden("Server access denied.")));
	}

	if room_unreachable {
		return Err!(Request(Forbidden("Server is not in room.")));
	}

	if server_can_see.is_some_and(is_false!()) {
		return Err!(Request(Forbidden("Server is not allowed to see event.")));
	}

	Ok(())
}

pub(super) async fn require_known_room(
	services: &Services,
	room_id: &RoomId,
	origin: &ServerName,
) -> Result {
	services
		.metadata
		.exists(room_id)
		.map(|exists| BoolExt::ok_or_else(exists, unknown_room))
		.await?;

	services
		.event_handler
		.acl_check(origin, room_id)
		.await
}

/// Takes a room's state lock, refusing the room as unknown if it was purged
/// while this waited.
///
/// A purge holds the lock throughout, so the rows the unlocked check read are
/// checked again under it, and a failed read is returned rather than taken for
/// an absence. The caller's unlocked check still answers an unknown room at
/// once, never waiting behind an outbound request that holds the lock.
#[tracing::instrument(level = "debug", skip(services))]
pub(super) async fn lock_known_room(
	services: &Services,
	room_id: &RoomId,
) -> Result<RoomMutexGuard> {
	let state_lock = services.state.mutex.lock(room_id).await;
	let exists = services
		.timeline
		.has_stored_events(room_id)
		.await?;

	exists
		.then_some(state_lock)
		.ok_or_else(unknown_room)
}

/// Removes this server's signature and content hash from a membership event it
/// serves as a template.
///
/// The joining server completes the event with its own. This server's signature
/// on a restricted join is what other servers accept as its authorisation, so
/// only `send_join` gives it, after checking the join rule itself.
pub(super) fn unsigned_template(mut event: CanonicalJsonObject) -> CanonicalJsonObject {
	event.retain(|key, _| !matches!(key.as_str(), "signatures" | "hashes"));
	event
}

fn unknown_room() -> Error { err!(Request(NotFound("Room is unknown to this server."))) }

/// Reads the state of a room at an event for a federation response.
///
/// The origin must pass the room's access check and the event must belong to
/// the room. The state comes back as event IDs, beside the room's version.
pub(super) async fn state_at_event(
	services: &Services,
	origin: &ServerName,
	room_id: &RoomId,
	event_id: &EventId,
) -> Result<StateAtEvent> {
	AccessCheck {
		services,
		origin,
		room_id,
		event_id: None,
	}
	.check()
	.await?;

	require_event_in_room(services, event_id, room_id).await?;

	let shortstatehash = services
		.state
		.pdu_shortstatehash(event_id)
		.await
		.map_err(|_| err!(Request(NotFound("PDU state not found."))))?;

	let state_ids = services
		.state_accessor
		.state_full_ids(shortstatehash)
		.map(at!(1))
		.collect()
		.map(Ok);

	let room_version = services.state.get_room_version(room_id);

	try_join(room_version, state_ids).await
}

pub(super) async fn require_event_in_room(
	services: &Services,
	event_id: &EventId,
	room_id: &RoomId,
) -> Result {
	#[derive(Deserialize)]
	struct PduRoomId {
		room_id: OwnedRoomId,
	}

	services
		.timeline
		.get::<PduRoomId>(event_id)
		.await
		.is_ok_and(|pdu| pdu.room_id == room_id)
		.then_some(())
		.ok_or_else(|| err!(Request(NotFound("Event not found."))))
}

/// Streams the auth chain of the state at an event and of the event itself.
///
/// Once the room has forked, the event's own auth events can fall outside the
/// state's chain, and a peer validating the event needs them too. The two are
/// walked separately and merged, so requests at the same state can share its
/// cached walk.
pub(super) fn walk_state_auth_chain<'a>(
	services: &'a Services,
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	state: &'a [OwnedEventId],
	event_id: &'a EventId,
) -> impl Stream<Item = OwnedEventId> + Send + 'a {
	let state_heads = state.iter().map(Borrow::borrow);
	let state_chain = short_auth_chain(services, room_id, room_version, state_heads);
	let event_chain = short_auth_chain(services, room_id, room_version, once(event_id));

	let chain = join(state_chain, event_chain)
		.map(|(state_chain, event_chain)| state_chain.into_iter().merge(event_chain).dedup());

	auth_chain_ids(services, chain)
}

/// Streams the auth chain of the state a federation response serves.
///
/// A walk that fails is logged and yields no events, so the response goes out
/// without the chain rather than failing whole.
pub(super) fn walk_auth_chain<'a, I>(
	services: &'a Services,
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	heads: I,
) -> impl Stream<Item = OwnedEventId> + Send + 'a
where
	I: Iterator<Item = &'a EventId> + Clone + ExactSizeIterator + Send + 'a,
{
	let chain = short_auth_chain(services, room_id, room_version, heads);

	auth_chain_ids(services, chain)
}

async fn short_auth_chain<'a, I>(
	services: &'a Services,
	room_id: &RoomId,
	room_version: &RoomVersionId,
	heads: I,
) -> Vec<ShortEventId>
where
	I: Iterator<Item = &'a EventId> + Clone + ExactSizeIterator + Send + 'a,
{
	services
		.auth_chain
		.get_auth_chain(room_id, room_version, heads)
		.await
		.inspect_err(|error| warn!(%room_id, %error, "Omitting the auth chain of a failed walk."))
		.unwrap_or_default()
}

fn auth_chain_ids<'a, F>(
	services: &'a Services,
	chain: F,
) -> impl Stream<Item = OwnedEventId> + Send + 'a
where
	F: Future + Send + 'a,
	F::Output: IntoIterator<Item = ShortEventId> + Send + 'a,
	<F::Output as IntoIterator>::IntoIter: Send + 'a,
{
	chain
		.map(|chain| {
			services
				.short
				.multi_get_eventid_from_short(chain.stream())
		})
		.flatten_stream()
		.ready_filter_map(Result::ok)
}

/// Reads an auth chain event for a federation response, or omits it.
///
/// An ancestor missing from storage is a normal backfill gap and is omitted
/// quietly, while any other read error is logged first. The rest of the chain
/// still goes out, so one unreadable event never fails the response.
pub(super) async fn auth_chain_pdu(
	services: &Services,
	event_id: &EventId,
	room_version: &RoomVersionId,
) -> Option<Box<RawJsonValue>> {
	services
		.federation
		.get_pdu_into(event_id, Some(room_version))
		.await
		.present()
		.inspect_err(|error| warn!(%event_id, %error, "Omitting unreadable auth event."))
		.ok()
		.flatten()
}

/// Reads a state event for a federation response, or omits it.
///
/// Every event the state names is expected in storage, so any read error, a
/// missing event included, is logged before the event is omitted. The rest of
/// the state still goes out, so one unreadable event never fails the response.
pub(super) async fn state_pdu(
	services: &Services,
	event_id: &EventId,
	room_version: &RoomVersionId,
) -> Option<Box<RawJsonValue>> {
	services
		.federation
		.get_pdu_into(event_id, Some(room_version))
		.await
		.inspect_err(|error| warn!(%event_id, %error, "Omitting unreadable state event."))
		.ok()
}

/// Whether a user would join by meeting a condition of the room's restricted
/// join rule.
///
/// It is false under any other join rule, which the auth rules judge by
/// themselves. They never read the conditions, so a user who meets none is
/// refused here, and so is everyone while the rule cannot be read. A user this
/// server cannot judge gets an error of its own, at which the joining server
/// may ask another server.
#[tracing::instrument(level = "debug", skip(services, room_version_rules), ret)]
pub(super) async fn joins_by_condition(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	room_version_rules: &RoomVersionRules,
) -> Result<bool> {
	let rules = &room_version_rules.authorization;

	if !rules.restricted_join_rule {
		return Ok(false);
	}

	let Some(event) = services
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomJoinRules, "")
		.await
		.present()?
	else {
		return Ok(false);
	};

	let content: RoomJoinRulesEventContent = event
		.get_content()
		.map_err(|_| err!(Request(Forbidden("The room's join rule cannot be read."))))?;

	let allow = match content.join_rule {
		| JoinRule::Restricted(restricted) => restricted.allow,
		| JoinRule::KnockRestricted(restricted) if rules.knock_restricted_join_rule =>
			restricted.allow,
		| _ => return Ok(false),
	};

	let standing = allow
		.iter()
		.stream()
		.broad_then(|rule| standing(services, user_id, rule))
		.ready_fold(Standing::Fails, Ord::max)
		.await;

	match standing {
		| Standing::Meets => Ok(true),
		| Standing::Unknown => Err!(Request(UnableToAuthorizeJoin(
			"This server cannot check every condition for joining the room."
		))),
		| Standing::Fails =>
			Err!(Request(Forbidden("The joining user meets no condition for joining the room."))),
	}
}

/// Judges one condition by the rooms this server is in.
///
/// Once it has left a room, its record of the members is out of date. A failed
/// read is logged and leaves the condition unknown as well, so another one that
/// is met still counts.
#[tracing::instrument(level = "trace", skip(services))]
async fn standing(services: &Services, user_id: &UserId, rule: &AllowRule) -> Standing {
	let AllowRule::RoomMembership(membership) = rule else {
		return Standing::Unknown;
	};

	let room_id = &membership.room_id;

	if !services.state_cache.resident(room_id).await {
		return Standing::Unknown;
	}

	match services
		.state_cache
		.try_is_joined(user_id, room_id)
		.await
	{
		| Ok(true) => Standing::Meets,
		| Ok(false) => Standing::Fails,
		| Err(error) => {
			warn!(%user_id, %room_id, %error, "Failed to read a joining user's membership.");
			Standing::Unknown
		},
	}
}

/// Reads the membership event a server submits, refusing one its route does not
/// take.
///
/// The event must set the route's membership for one of the origin's own users,
/// in the room the path names. The room's ACL has admitted the origin, and so
/// that user's server. The content and the user are returned.
pub(super) fn submitted_membership(
	pdu: &RawJsonValue,
	origin: &ServerName,
	room_id: &RoomId,
	membership: &MembershipState,
) -> Result<(RoomMemberEventContent, OwnedUserId)> {
	let event: SubmittedMembership = serde_json::from_str(pdu.get()).map_err(|e| {
		err!(Request(InvalidParam(
			debug_warn!(error = %e, "Event is not a readable membership event.")
		)))
	})?;

	if event.room_id != room_id {
		return Err!(Request(InvalidParam("Event is for another room than the request.")));
	}

	if event.event_type != StateEventType::RoomMember {
		return Err!(Request(InvalidParam("Event type is not m.room.member.")));
	}

	if event.content.membership != *membership {
		return Err!(Request(InvalidParam("Event does not set the membership {membership}.")));
	}

	if event.sender.server_name() != origin {
		return Err!(Request(InvalidParam("Event sender is not a user of the origin server.")));
	}

	if event.state_key != event.sender {
		return Err!(Request(InvalidParam("Event state_key does not match its sender.")));
	}

	Ok((event.content, event.sender))
}

/// Refuses an event whose `origin` key is present but names no server.
///
/// The key may be absent: a membership route attributes the event to the
/// request's authenticated origin, never to this value.
pub(super) fn check_origin_field(event: &CanonicalJsonObject) -> Result {
	match event.get("origin") {
		| None => Ok(()),
		| Some(CanonicalJsonValue::String(origin)) => <&ServerName>::try_from(origin.as_str())
			.map(drop)
			.map_err(|e| err!(Request(BadJson("Event has an invalid origin server name: {e}")))),
		| Some(_) => Err!(Request(BadJson("Event origin is not a server name string."))),
	}
}
