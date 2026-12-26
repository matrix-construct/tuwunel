use std::{collections::HashSet, time::Duration};

use futures::{
	FutureExt, StreamExt, TryFutureExt, TryStreamExt,
	future::{join, ready},
	stream::iter,
};
use ruma::{
	CanonicalJsonObject, OwnedServerName, RoomId, RoomVersionId, ServerName, UserId,
	api::{
		error::ErrorKind,
		federation::membership::{
			create_leave_event::v2::Request as SendLeave,
			prepare_leave_event::v1::Request as MakeLeave,
		},
	},
	canonical_json::to_canonical_value,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_core::{
	Err, Error, Result, boxed, debug_info, debug_warn,
	either::{Left, Right},
	err, implement,
	itertools::Itertools,
	utils::{
		FutureBoolExt, ReadyExt,
		future::{ReadyBoolExt, within},
		millis_since_unix_epoch,
	},
	warn,
};
use tuwunel_matrix::{
	Event, PduCount,
	pdu::{PduBuilder, PduEvent, check_fields, check_size},
	room_version::rules,
};

use super::{Answer, Service, checked_answer};
use crate::{
	federation::{Candidates, WhenAllBackedOff},
	rooms::{state_cache::MembershipUpdate, timeline::RoomMutexGuard},
};

/// How long the other servers have to take a leave from this server, all of them
/// together.
///
/// They are asked one at a time while the caller holds the room's state lock and
/// a client waits, and each unresponsive one costs a timeout.
const REMOTE_LEAVE_LIMIT: Duration = Duration::from_secs(30);

/// How many servers get their turn within the limit, even when each is silent.
///
/// The last one to ask may use all that is left, since nobody waits behind it.
const TURNS: u32 = 3;

/// How long the room's policy server has to sign the last local member's leave.
///
/// It is part of `REMOTE_LEAVE_LIMIT`, and leaves time to send the event on.
const POLICY_LIMIT: Duration = Duration::from_secs(10);

/// Why a leave goes through another server.
///
/// It decides which servers are asked, for how long, and whether the leave can
/// be refused.
#[derive(Clone, Copy)]
enum Through {
	/// This server is not in the room, and the user withdraws an invite or a
	/// knock.
	Withdrawal,

	/// This server removes the user from a room it is deleting.
	Eviction,

	/// The user is the last local member, and the room is deleted next.
	LastLeave,
}

/// One leave through another server.
///
/// `member` is the user's own content in the room, when it could be read, and
/// `limit` is the time all servers have together.
struct RemoteLeave<'a> {
	user_id: &'a UserId,
	room_id: &'a RoomId,
	reason: Option<String>,
	member: Option<RoomMemberEventContent>,
	through: Through,
	limit: Duration,
}

/// Why no other server took a leave.
///
/// A refusal is the caller's error. A failure is logged, and the user leaves
/// here all the same.
enum Untaken {
	/// The leave itself is refused.
	Refused(Error),

	/// No server could be asked, or the one asked did not take it.
	Failed(Error),
}

impl From<Error> for Untaken {
	#[inline]
	fn from(error: Error) -> Self { Self::Failed(error) }
}

/// Leaves a room for a local user, or withdraws the user's invite or knock.
///
/// When `remote_leave_now` is set, or this server is not in the room and the
/// user has a pending invite or knock, or no member event readable from its
/// state, another server is asked to make the leave, best effort and within
/// `REMOTE_LEAVE_LIMIT`, and the membership is then cleared here. Otherwise the
/// leave is handled locally.
#[implement(Service)]
// cross-crate codegen firewall
#[boxed]
#[tracing::instrument(
    name = "leave",
    level = "debug",
    skip_all,
    fields(%room_id, %user_id)
)]
pub async fn leave<'a>(
	&'a self,
	user_id: &'a UserId,
	room_id: &'a RoomId,
	reason: Option<String>,
	remote_leave_now: bool,
	state_lock: &'a RoomMutexGuard,
) -> Result {
	let member_event = self.room_member(user_id, room_id).await;
	let resident = self.services.state_cache.resident(room_id).await;

	// Old room state can hide a pending invite or knock, which is stored as a summary.
	let state_cache = &self.services.state_cache;
	let pending = state_cache
		.is_invited(user_id, room_id)
		.or(state_cache.is_knocked(user_id, room_id));

	let no_local_membership = ready(member_event.is_err()).or(pending);

	if remote_leave_now || (!resident && no_local_membership.await) {
		let member = member_event.ok().filter(|_| resident);
		let through = match resident {
			| true => Through::Eviction,
			| false => Through::Withdrawal,
		};

		self.leave_via_remote(RemoteLeave {
			user_id,
			room_id,
			reason,
			member,
			through,
			limit: REMOTE_LEAVE_LIMIT,
		})
		.await
	} else {
		self.leave_locally(user_id, room_id, reason, member_event, state_lock)
			.await
	}
}

/// Leaves a room through another server in it, for the last local member of a
/// room about to be deleted.
///
/// A leave too large to send, or refused by the room's policy server, is an
/// error and changes nothing, as when the leave is made here. That no server takes it within
/// `REMOTE_LEAVE_LIMIT` is only logged, and the membership is cleared here all
/// the same. The caller holds the room's state lock.
#[implement(Service)]
// size firewall
#[boxed]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
		%user_id,
	),
)]
pub async fn leave_through_room<'a>(
	&'a self,
	user_id: &'a UserId,
	room_id: &'a RoomId,
	reason: Option<String>,
	_state_lock: &'a RoomMutexGuard,
) -> Result {
	let member = self
		.room_member(user_id, room_id)
		.map(Result::ok)
		.await;

	self.leave_via_remote(RemoteLeave {
		user_id,
		room_id,
		reason,
		member,
		through: Through::LastLeave,
		limit: REMOTE_LEAVE_LIMIT,
	})
	.await
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn room_member(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<RoomMemberEventContent> {
	self.services
		.state_accessor
		.room_state_get_content(room_id, &StateEventType::RoomMember, user_id.as_str())
		.await
}

#[implement(Service)]
async fn leave_via_remote(
	&self,
	RemoteLeave {
		user_id,
		room_id,
		reason,
		member,
		through,
		limit,
	}: RemoteLeave<'_>,
) -> Result {
	let is_banned = self.services.metadata.is_banned(room_id);
	let is_disabled = self.services.metadata.is_disabled(room_id);

	if is_banned.or(is_disabled).await {
		return self
			.clear_local_leave(user_id, room_id, reason)
			.await;
	}

	let content = match (member, through) {
		| (Some(member), _) => departed(member, reason),
		// The room may have been shown another profile, which could not be read.
		| (None, Through::Eviction | Through::LastLeave) => leave_content(reason),
		| (None, Through::Withdrawal) =>
			self.services
				.profile
				.fill_content(user_id, leave_content(reason))
				.await,
	};

	let handshake = self.remote_leave(user_id, room_id, &content, through, limit);
	let left = within(limit, handshake, "no server took the leave in time")
		.map_err(Untaken::Failed)
		.map(Result::flatten)
		.await;

	match left {
		| Ok(()) => {},
		| Err(Untaken::Refused(e)) => return Err(e),
		| Err(Untaken::Failed(error)) =>
			warn!(%user_id, %room_id, %error, "Failed to leave room remotely"),
	}

	self.clear_local_leave(user_id, room_id, content.reason)
		.await
}

#[implement(Service)]
async fn leave_locally(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	member_event: Result<RoomMemberEventContent>,
	state_lock: &RoomMutexGuard,
) -> Result {
	let Ok(event) = member_event else {
		debug_warn!(
			"Trying to leave a room you are not a member of, marking room as left locally."
		);

		return self
			.clear_local_leave(user_id, room_id, reason)
			.await;
	};

	if !is_leaveable(&event.membership) {
		debug_warn!(
			current = ?event.membership,
			"Room state shows non-leaveable membership; clearing local caches.",
		);

		return self
			.clear_local_leave(user_id, room_id, reason)
			.await;
	}

	let content = departed(event, reason);
	let build_result = self
		.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(user_id.to_string(), &content),
			user_id,
			room_id,
			state_lock,
		)
		.await;

	// On state-res auth-check rejection, re-read membership. The pre-check above
	// and the auth_check inside build_and_append_pdu both run under state_lock,
	// so they observe the same state; re-reading here narrows the swallow to
	// non-leaveable membership (Leave/Ban/_Custom), which is the stale-state
	// population this branch targets. Genuine auth_check rejections against
	// fresh Invite/Join/Knock state propagate unchanged.
	match build_result {
		| Ok(_) => Ok(()),
		| Err(Error::AuthCheck(inner)) => {
			let current = self
				.room_member(user_id, room_id)
				.map_ok(|content| content.membership)
				.await;

			if current.as_ref().is_ok_and(is_leaveable) {
				return Err(Error::AuthCheck(inner));
			}

			warn!(
				error = %inner,
				?current,
				"Auth refused self-leave PDU; clearing local caches.",
			);

			self.clear_local_leave(user_id, room_id, content.reason)
				.await
		},
		| Err(e) => Err(e),
	}
}

#[implement(Service)]
async fn clear_local_leave(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
) -> Result {
	// Preserve the departure position used for history visibility.
	if self
		.services
		.state_cache
		.user_membership(user_id, room_id)
		.map(|membership| membership.as_ref().is_some_and(is_leaveable))
		.is_false()
		.await
	{
		return Ok(());
	}

	let count = self.services.globals.next_count();

	self.services
		.state_cache
		.update_membership(MembershipUpdate::self_sent(
			room_id,
			user_id,
			leave_content(reason),
			PduCount::Normal(*count),
		))
		.await
}

/// Leaves through the first remote server that accepts the request.
///
/// While this server is in the room, the room's other servers are asked, each of
/// which can take the leave. Otherwise every server that might withdraw the
/// invite or the knock is asked. The room's policy server is asked to sign the
/// last local member's leave, as it is for a leave made here.
#[implement(Service)]
#[tracing::instrument(name = "remote", level = "debug", skip_all)]
async fn remote_leave(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	content: &RoomMemberEventContent,
	through: Through,
	limit: Duration,
) -> Result<(), Untaken> {
	// Measured before a server's template can add to it, so none can hold the
	// user in the room.
	if matches!(through, Through::LastLeave) {
		check_size(content).map_err(Untaken::Refused)?;
	}

	let servers = match through {
		| Through::Withdrawal => Left(self.withdrawal_servers(user_id, room_id).await),
		| Through::Eviction | Through::LastLeave => Right(self.resident_servers(room_id).await),
	};

	let (room_version_id, template, remote_server) = self
		.leave_template(user_id, room_id, servers, limit)
		.await?;

	let (event, pdu) = self.leave_event(user_id, room_id, content, template, &room_version_id)?;

	let event = match through {
		| Through::Withdrawal | Through::Eviction => event,
		| Through::LastLeave => self.with_policy_signature(event, &pdu).await?,
	};

	let event = self
		.services
		.federation
		.format_pdu_into(event, Some(&room_version_id))
		.await;

	let request = SendLeave {
		room_id: room_id.to_owned(),
		event_id: pdu.event_id,
		pdu: event,
	};

	self.services
		.federation
		.execute(&remote_server, request)
		.await?;

	Ok(())
}

/// Finds a server that gives a usable template of the user's leave.
///
/// The servers are asked in turn, up to the first usable answer. When none
/// gives one, the last failure is the error. Every server but the last has only
/// its share of `limit`, so a silent one leaves time to ask the next.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn leave_template<Servers>(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	servers: Servers,
	limit: Duration,
) -> Result<Answer<RoomVersionId>>
where
	Servers: Iterator<Item = OwnedServerName> + Send,
{
	let share = limit.checked_div(TURNS).unwrap_or(limit);
	let nobody =
		err!(BadServerResponse("No remote server available to assist in leaving {room_id}."));

	// The fold goes on past an error and stops at an answer, so the two trade places.
	iter(servers.with_position())
		.map(Ok)
		.try_fold(nobody, async |_, (position, server)| {
			let limit = if position.is_last { limit } else { share };

			self.make_leave(user_id, room_id, &server, limit)
				.await
				.map_or_else(Ok, Err)
		})
		.map(|found| found.map_or_else(Ok, Err))
		.await
}

/// Asks one server for a template of the user's leave, and checks the answer.
///
/// An answer without a room version this server supports is an error, as is a
/// template of any other event, or no answer within `limit`.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%server,
	),
)]
async fn make_leave(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	server: &ServerName,
	limit: Duration,
) -> Result<Answer<RoomVersionId>> {
	let request = MakeLeave {
		room_id: room_id.to_owned(),
		user_id: user_id.to_owned(),
	};

	let response = self
		.services
		.federation
		.execute_within(server, request, limit)
		.await?;

	let supported = |version: &RoomVersionId| {
		self.services
			.config
			.supported_room_version(version)
	};

	let Some(room_version_id) = response.room_version.filter(supported) else {
		return Err!(BadServerResponse(
			"{server} named no supported room version for {room_id}."
		));
	};

	let answer = (room_version_id, &*response.event);

	checked_answer(answer, server, room_id, user_id, &MembershipState::Leave)
}

/// Completes and signs the user's leave from a server's template.
///
/// The event is returned both as signed, to send, and parsed, to ask the policy
/// server about.
#[implement(Service)]
fn leave_event(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	content: &RoomMemberEventContent,
	template: CanonicalJsonObject,
	room_version_id: &RoomVersionId,
) -> Result<(CanonicalJsonObject, PduEvent)> {
	let rules = rules(room_version_id)?;
	let content = to_canonical_value(content)?;
	let origin_server_ts = millis_since_unix_epoch().try_into()?;
	let event = self.member_event(template, content, origin_server_ts, room_id, user_id);
	let (event, event_id) = self.signed_event(event, room_version_id)?;

	check_fields(&event, &rules.event_format)?;

	let pdu = PduEvent::from_object_and_eventid(&event_id, event.clone())?;

	Ok((event, pdu))
}

/// Has the room's policy server, if any, sign the last local member's leave.
///
/// A refusal is an error. When no answer comes within `POLICY_LIMIT` the leave
/// goes out without the policy server's signature, since a silent one may not
/// keep a user in a room.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn with_policy_signature(
	&self,
	event: CanonicalJsonObject,
	pdu: &PduEvent,
) -> Result<CanonicalJsonObject, Untaken> {
	let event_handler = &self.services.event_handler;
	let Some(outgoing) = event_handler
		.outgoing_policy(&pdu.room_id, pdu.kind(), pdu.state_key())
		.await
	else {
		return Ok(event);
	};

	event_handler
		.sign_outgoing_with(&outgoing.answer_within(POLICY_LIMIT), event, pdu)
		.boxed() // size firewall
		.map_err(untaken)
		.await
}

/// Tells a policy server's refusal from a signature the event has no room for.
///
/// The user's own content was measured before, so a template took up the room,
/// and a server may not hold the user back with one. A policy server's own
/// error keeps its remote form, whatever its code.
fn untaken(error: Error) -> Untaken {
	if matches!(error, Error::Request(ErrorKind::TooLarge, ..)) {
		Untaken::Failed(error)
	} else {
		Untaken::Refused(error)
	}
}

/// The room's other servers, those known to be reachable first.
///
/// One in backoff is passed over while others remain. A server that has left the
/// room is never among them, even the one its ID names: it could not take the
/// leave, and being reachable it would displace a member in backoff.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn resident_servers(&self, room_id: &RoomId) -> impl Iterator<Item = OwnedServerName> {
	let servers: Candidates = self
		.services
		.state_cache
		.room_servers(room_id)
		.ready_filter(|server| !self.services.globals.server_is_ours(server))
		.map(ToOwned::to_owned)
		.collect()
		.await;

	self.services
		.federation
		.rank_candidates(servers, WhenAllBackedOff::Attempt)
		.await
		.into_iter()
}

/// Every other server that may be able to withdraw the user's invite or knock.
///
/// Only one may know of it, so none is passed over, one in backoff included.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn withdrawal_servers(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> impl Iterator<Item = OwnedServerName> {
	let invite_servers = self
		.services
		.state_cache
		.servers_invite_via(room_id);

	let room_servers = self
		.services
		.state_cache
		.room_servers(room_id)
		.map(ToOwned::to_owned);

	let servers = invite_servers.chain(room_servers).collect();

	let invite_state = self
		.services
		.state_cache
		.invite_state(user_id, room_id);

	let (servers, invite_state) = join(servers, invite_state).await;

	let (state, is_knock) = match invite_state {
		| Ok(state) => (state, false),
		| _ =>
			self.services
				.state_cache
				.knock_state(user_id, room_id)
				.map(Result::unwrap_or_default)
				.map(|state| (state, true))
				.await,
	};

	let extend_servers = |mut servers: HashSet<OwnedServerName>| {
		servers.extend(
			state
				.iter()
				.filter_map(|event| event.get_field("sender").ok().flatten())
				.filter_map(|sender: &str| UserId::parse(sender).ok())
				.filter(|sender| !is_knock || !self.services.globals.user_is_local(sender))
				.map(|sender| sender.server_name().to_owned()),
		);

		servers.insert(user_id.server_name().to_owned());
		if let Some(room_id_server_name) = room_id.server_name() {
			servers.insert(room_id_server_name.to_owned());
		}

		servers
	};

	let servers = extend_servers(servers);

	debug_info!(?servers, "Servers to ask for the withdrawal.");

	servers
		.into_iter()
		.filter(|server| !self.services.globals.server_is_ours(server))
}

/// Turns a member's own content into that of their leave.
///
/// The room's own display name and avatar for them stay.
fn departed(member: RoomMemberEventContent, reason: Option<String>) -> RoomMemberEventContent {
	RoomMemberEventContent {
		membership: MembershipState::Leave,
		reason,
		join_authorized_via_users_server: None,
		is_direct: false,
		..member
	}
}

fn leave_content(reason: Option<String>) -> RoomMemberEventContent {
	RoomMemberEventContent {
		reason,
		..RoomMemberEventContent::new(MembershipState::Leave)
	}
}

/// Membership states permitted to transition to `Leave` via a self-leave PDU.
/// ruma's `MembershipState` is `#[non_exhaustive]`; future variants are
/// conservatively treated as non-leaveable.
fn is_leaveable(state: &MembershipState) -> bool {
	matches!(state, MembershipState::Invite | MembershipState::Join | MembershipState::Knock,)
}

#[cfg(test)]
mod tests;
