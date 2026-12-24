use std::{collections::HashSet, time::Duration};

use futures::{
	FutureExt, StreamExt, TryFutureExt,
	future::{join, ready},
};
use ruma::{
	OwnedServerName, RoomId, UserId,
	api::federation,
	canonical_json::to_canonical_value,
	events::{
		AnyStrippedStateEvent, StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	serde::Raw,
};
use tuwunel_core::{
	Err, Error, Result, boxed, debug_info, debug_warn,
	either::{Left, Right},
	implement,
	utils::{
		FutureBoolExt, ReadyExt,
		future::{ReadyBoolExt, within},
		millis_since_unix_epoch,
	},
	warn,
};
use tuwunel_matrix::{
	PduCount,
	pdu::{PduBuilder, check_fields},
	room_version,
};

use super::{Service, checked_answer};
use crate::{
	federation::{Candidates, WhenAllBackedOff},
	rooms::{state_cache::MembershipUpdate, timeline::RoomMutexGuard},
};

/// How long the room's other servers have to take a leave from this server while
/// it is in the room itself.
///
/// They are asked one at a time while the caller holds the room's state lock and
/// a client waits, and each unresponsive one costs a timeout.
const RESIDENT_LEAVE_LIMIT: Duration = Duration::from_secs(30);

/// Leaves a room for a local user, or withdraws the user's invite or knock.
///
/// When `remote_leave_now` is set, or this server is not in the room and the
/// user has a knock or no member event readable from its state, a resident
/// server is asked to make the leave, best effort, and the membership is then
/// cleared here. Otherwise the leave is handled locally. While this server is
/// in the room, the asking ends within `RESIDENT_LEAVE_LIMIT`.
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
	let leave_content = RoomMemberEventContent {
		membership: MembershipState::Leave,
		reason: reason.clone(),
		join_authorized_via_users_server: None,
		is_direct: false,
		avatar_url: None,
		displayname: None,
		third_party_invite: None,
		blurhash: None,
	};

	let member_event = self
		.services
		.state_accessor
		.room_state_get_content::<RoomMemberEventContent>(
			room_id,
			&StateEventType::RoomMember,
			user_id.as_str(),
		)
		.await;

	let resident = self
		.services
		.state_cache
		.server_in_room(self.services.globals.server_name(), room_id)
		.await;

	// A remote knock stores only its summary, so room state never shows it.
	let knocked = self
		.services
		.state_cache
		.is_knocked(user_id, room_id);

	let no_local_membership = ready(member_event.is_err()).or(knocked);

	if remote_leave_now || (!resident && no_local_membership.await) {
		self.leave_via_remote(user_id, room_id, reason, leave_content, resident)
			.await
	} else {
		self.leave_locally(user_id, room_id, reason, leave_content, member_event, state_lock)
			.await
	}
}

#[implement(Service)]
async fn leave_via_remote(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	leave_content: RoomMemberEventContent,
	resident: bool,
) -> Result {
	let is_banned = self.services.metadata.is_banned(room_id);
	let is_disabled = self.services.metadata.is_disabled(room_id);

	if is_banned.or(is_disabled).await {
		return self
			.clear_local_leave(user_id, room_id, leave_content, None)
			.await;
	}

	let handshake = self.remote_leave(user_id, room_id, reason, resident);
	let left = if resident {
		within(RESIDENT_LEAVE_LIMIT, handshake, "no server took the leave in time")
			.map(Result::flatten)
			.await
	} else {
		handshake.await
	};

	if let Err(e) = left {
		warn!(%user_id, "Failed to leave room {room_id} remotely: {e}");
	}

	let last_state = self
		.last_known_strip_state(user_id, room_id)
		.await;

	self.clear_local_leave(user_id, room_id, leave_content, last_state)
		.await
}

#[implement(Service)]
async fn last_known_strip_state(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> Option<Vec<Raw<AnyStrippedStateEvent>>> {
	self.services
		.state_cache
		.invite_state(user_id, room_id)
		.or_else(|_| {
			self.services
				.state_cache
				.knock_state(user_id, room_id)
		})
		.or_else(|_| {
			self.services
				.state_cache
				.left_state(user_id, room_id)
		})
		.await
		.ok()
}

#[implement(Service)]
async fn leave_locally(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	leave_content: RoomMemberEventContent,
	member_event: Result<RoomMemberEventContent>,
	state_lock: &RoomMutexGuard,
) -> Result {
	let Ok(event) = member_event else {
		debug_warn!(
			"Trying to leave a room you are not a member of, marking room as left locally."
		);

		return self
			.clear_local_leave(user_id, room_id, leave_content, None)
			.await;
	};

	if !is_leaveable(&event.membership) {
		debug_warn!(
			current = ?event.membership,
			"Room state shows non-leaveable membership; clearing local caches.",
		);

		return self
			.clear_local_leave(user_id, room_id, leave_content, None)
			.await;
	}

	let build_result = self
		.services
		.timeline
		.build_and_append_pdu(
			PduBuilder::state(user_id.to_string(), &RoomMemberEventContent {
				membership: MembershipState::Leave,
				reason,
				join_authorized_via_users_server: None,
				is_direct: false,
				..event
			}),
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
				.services
				.state_accessor
				.room_state_get_content::<RoomMemberEventContent>(
					room_id,
					&StateEventType::RoomMember,
					user_id.as_str(),
				)
				.await
				.map(|c| c.membership);

			if current.as_ref().is_ok_and(is_leaveable) {
				return Err(Error::AuthCheck(inner));
			}

			warn!(
				error = %inner,
				?current,
				"Auth refused self-leave PDU; clearing local caches.",
			);

			self.clear_local_leave(user_id, room_id, leave_content, None)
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
	leave_content: RoomMemberEventContent,
	last_state: Option<Vec<Raw<AnyStrippedStateEvent>>>,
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
		.update_membership(MembershipUpdate {
			last_state,
			..MembershipUpdate::self_sent(
				room_id,
				user_id,
				leave_content,
				PduCount::Normal(*count),
			)
		})
		.await
}

/// Leaves through the first remote server that accepts the request.
///
/// While this server is in the room, the room's other servers are asked, each of
/// which can take the leave. Otherwise every server that might withdraw the
/// invite or the knock is asked.
#[implement(Service)]
#[tracing::instrument(name = "remote", level = "debug", skip_all)]
async fn remote_leave(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	resident: bool,
) -> Result {
	let servers = if resident {
		Left(self.resident_servers(room_id).await)
	} else {
		Right(self.withdrawal_servers(user_id, room_id).await)
	};

	let mut made_leave =
		Err!(BadServerResponse("No remote server available to assist in leaving {room_id}."));

	for remote_server in servers {
		let make_leave_response = self
			.services
			.federation
			.execute(&remote_server, federation::membership::prepare_leave_event::v1::Request {
				room_id: room_id.to_owned(),
				user_id: user_id.to_owned(),
			})
			.and_then(|response| {
				let answer = (response.room_version, &*response.event);
				let membership = &MembershipState::Leave;

				ready(checked_answer(answer, &remote_server, room_id, user_id, membership))
			})
			.await;

		made_leave = make_leave_response;

		if made_leave.is_ok() {
			break;
		}
	}

	let (room_version_id, template, remote_server) = made_leave?;

	let Some(room_version_id) = room_version_id else {
		return Err!(BadServerResponse(warn!(
			"No room version was returned by {remote_server} for {room_id}, room version is \
			 likely not supported by tuwunel"
		)));
	};

	if !self
		.services
		.config
		.supported_room_version(&room_version_id)
	{
		return Err!(BadServerResponse(warn!(
			"Remote room version {room_version_id} for {room_id} is not supported by conduwuit",
		)));
	}

	let room_version_rules = room_version::rules(&room_version_id)?;

	let content = self
		.services
		.profile
		.fill_content(user_id, RoomMemberEventContent {
			reason,
			..RoomMemberEventContent::new(MembershipState::Leave)
		})
		.await;

	let content = to_canonical_value(content)?;
	let origin_server_ts = millis_since_unix_epoch().try_into()?;
	let event = self.member_event(template, content, origin_server_ts, room_id, user_id);
	let (event, event_id) = self.signed_event(event, &room_version_id)?;

	check_fields(&event, &room_version_rules.event_format)?;

	let pdu = self
		.services
		.federation
		.format_pdu_into(event, Some(&room_version_id))
		.await;

	self.services
		.federation
		.execute(&remote_server, federation::membership::create_leave_event::v2::Request {
			room_id: room_id.to_owned(),
			event_id,
			pdu,
		})
		.await?;

	Ok(())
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

/// Membership states permitted to transition to `Leave` via a self-leave PDU.
/// ruma's `MembershipState` is `#[non_exhaustive]`; future variants are
/// conservatively treated as non-leaveable.
fn is_leaveable(state: &MembershipState) -> bool {
	matches!(state, MembershipState::Invite | MembershipState::Join | MembershipState::Knock,)
}

#[cfg(test)]
mod tests;
