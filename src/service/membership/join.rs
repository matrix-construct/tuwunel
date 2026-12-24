mod admission;

use std::{
	borrow::Borrow,
	collections::{BTreeMap, BTreeSet, HashMap, HashSet},
	iter::once,
	sync::Arc,
};

use futures::{
	FutureExt, StreamExt, TryFutureExt, TryStreamExt,
	future::{join, ready},
};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedServerName, OwnedUserId,
	RoomId, RoomOrAliasId, RoomVersionId, UserId,
	api::{
		error::ErrorKind,
		federation,
		federation::{
			event::get_room_state::v1::{Request as StateRequest, Response as StateResponse},
			membership::create_join_event::v2::RoomState,
		},
	},
	canonical_json::to_canonical_value,
	events::{
		StateEventType,
		room::{
			join_rules::RoomJoinRulesEventContent,
			member::{MembershipState, RoomMemberEventContent},
		},
	},
	room::{AllowRule, JoinRule},
	room_version_rules::RoomVersionRules,
};
use serde_json::value::to_raw_value;
use tuwunel_core::{
	Err, Error, Result, at, boxed, debug, debug_info, debug_warn, err, error, implement, info,
	result::NotFound,
	trace,
	utils::{
		BoolExt, future::ExtExt, json::serialized_len, math::Expected, millis_since_unix_epoch,
		shuffle,
	},
	warn,
};
use tuwunel_matrix::{
	event::gen_event_id_canonical_json,
	pdu::{Pdu, PduBuilder, check_fields, into_outgoing_federation},
	room::state::resolution as state_res,
	room_version::rules as room_version_rules,
};

use self::admission::SendJoinEvents;
use super::{Answer, Service, checked_answer};
use crate::{
	Services,
	federation::{Candidates, WhenAllBackedOff},
	profile::check_member_content,
	rooms::{
		short::ShortStateHash,
		state::{Events, IdMapState, RoomMutexGuard},
		state_compressor::{CompressedState, HashSetCompressStateEvent},
		timeline::{JoinState, RawPduId},
	},
};

/// Keys a client may not set on `/join`, because the server owns them.
///
/// The `/join` route and `merge_member_content` both drop them, so the merged
/// member event never carries one from a client.
const RESERVED_JOIN_KEYS: [&str; 3] =
	["reason", "third_party_signed", "join_authorised_via_users_server"];

/// What a make_join answer gives, whose room version the spec makes optional.
type MadeJoin = Answer<Option<RoomVersionId>>;

#[derive(Debug)]
pub struct Join<'a> {
	pub sender_user: &'a UserId,
	pub room_id: &'a RoomId,
	pub orig_room_id: Option<&'a RoomOrAliasId>,
	pub reason: Option<String>,
	pub servers: &'a [OwnedServerName],
	pub is_appservice: bool,
	pub extra_content: Option<CanonicalJsonObject>,
}

#[implement(Service)]
// cross-crate codegen firewall
#[boxed]
#[tracing::instrument(
	name = "join",
	level = "debug",
	skip_all,
	fields(%sender_user, %room_id)
)]
pub async fn join<'a>(
	&'a self,
	Join {
		sender_user,
		room_id,
		orig_room_id,
		reason,
		servers,
		is_appservice,
		extra_content,
	}: Join<'a>,
) -> Result {
	let servers =
		get_servers_for_room(&self.services, sender_user, room_id, orig_room_id, servers).await?;

	let vetted = self
		.services
		.antispam
		.may_join(sender_user, room_id)
		.await?;

	let (federation_lock, state_lock) = self.lock_join(room_id, &servers).await;

	self.check_room_ban(sender_user, room_id).await?;

	let user_is_guest = !is_appservice && self.services.users.is_guest(sender_user).await;

	if user_is_guest
		&& !self
			.services
			.state_accessor
			.guest_can_join(room_id)
			.await
	{
		return Err!(Request(Forbidden("Guests are not allowed to join this room")));
	}

	if self
		.services
		.state_cache
		.is_joined(sender_user, room_id)
		.await
	{
		debug_warn!(%sender_user, %room_id, "User is already joined.");
		return Ok(());
	}

	self.services
		.antispam
		.confirm_join(vetted, sender_user, room_id)
		.await?;

	// Resolved state can lag a federated re-invite; trust the invite index.
	if self
		.banned_from_resident_room(sender_user, room_id)
		.await
		&& self
			.services
			.state_cache
			.is_invited(sender_user, room_id)
			.await
			.is_false()
	{
		debug_warn!(%sender_user, %room_id, "Banned user attempted to join.");
		return Err!(Request(Forbidden("You are banned from the room.")));
	}

	match federation_lock {
		| Some(federation_lock) if !self.is_local_join(room_id, &servers).await =>
			self.join_remote(
				sender_user,
				room_id,
				reason,
				&servers,
				federation_lock,
				state_lock,
				extra_content,
			)
			.boxed() // cold arm: remote join
			.await?,
		| federation_lock => {
			drop(federation_lock);
			self.join_local(sender_user, room_id, reason, &servers, state_lock, extra_content)
				.debug_boxed() // size firewall
				.await?;
		},
	}

	Ok(())
}

/// Refuses `/join` extras that a join would refuse once it is under way.
///
/// The route retries a failed join on other servers, and a refused body fails
/// the same way on every attempt, so it is refused here before one is made. A
/// join by a member changes nothing, so a member's extras pass.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn check_extra_content(
	&self,
	sender_user: &UserId,
	room_id: &RoomId,
	extra_content: Option<&CanonicalJsonObject>,
) -> Result {
	if extra_content.is_none()
		|| self
			.services
			.state_cache
			.is_joined(sender_user, room_id)
			.await
	{
		return Ok(());
	}

	let content = RoomMemberEventContent::new(MembershipState::Join);

	self.merged_join_content(sender_user, content, extra_content)
		.await
		.map(drop)
}

#[implement(Service)]
async fn merged_join_content(
	&self,
	sender_user: &UserId,
	content: RoomMemberEventContent,
	extra_content: Option<&CanonicalJsonObject>,
) -> Result<CanonicalJsonValue> {
	let content = self
		.services
		.profile
		.fill_content(sender_user, content)
		.await;

	let max_bytes = self
		.services
		.config
		.profile
		.member_event_max_bytes;

	merge_member_content(max_bytes, content, extra_content)
}

/// Refuses a user joining a room this server has banned.
///
/// Server admins may still join it.
#[implement(Service)]
pub(crate) async fn check_room_ban(&self, sender_user: &UserId, room_id: &RoomId) -> Result {
	if self.services.metadata.is_banned(room_id).await
		&& !self
			.services
			.admin
			.user_is_admin(sender_user)
			.await
	{
		return Err!(Request(Forbidden("This room is banned on this homeserver.")));
	}

	Ok(())
}

/// Acquires the room's federation and state mutexes in canonical order.
///
/// A remote join needs both mutexes, but the branch is final only under the
/// state mutex. The unlocked prediction is revalidated under the locks, so
/// correctness does not depend on it.
#[implement(Service)]
async fn lock_join(
	&self,
	room_id: &RoomId,
	servers: &[OwnedServerName],
) -> (Option<RoomMutexGuard>, RoomMutexGuard) {
	if !self.is_local_join(room_id, servers).await {
		let (federation_lock, state_lock) = self.lock_join_remote(room_id).await;

		return (Some(federation_lock), state_lock);
	}

	let state_lock = self.services.state.mutex.lock(room_id).await;

	if self.is_local_join(room_id, servers).await {
		return (None, state_lock);
	}

	drop(state_lock);
	let (federation_lock, state_lock) = self.lock_join_remote(room_id).await;

	(Some(federation_lock), state_lock)
}

/// Whether this server builds the join itself rather than asking a remote one.
///
/// A resident server builds it. With no remote server to ask, a server that
/// left builds it on the last state it held, which needs a forward extremity
/// to reference; a room unknown here has none, so the remote branch refuses it.
/// An unreadable frontier takes the local branch, which re-reads it and refuses
/// to build on an empty one.
#[implement(Service)]
async fn is_local_join(&self, room_id: &RoomId, servers: &[OwnedServerName]) -> bool {
	(self.no_remote_server(servers)
		&& self
			.services
			.state
			.has_forward_extremities(room_id)
			.inspect_err(|error| warn!(%room_id, %error, "Unreadable forward extremities."))
			.unwrap_or_else(|_| true)
			.await)
		|| self
			.services
			.state_cache
			.server_in_room(self.services.globals.server_name(), room_id)
			.await
}

#[implement(Service)]
async fn lock_join_remote(&self, room_id: &RoomId) -> (RoomMutexGuard, RoomMutexGuard) {
	// Hold federation before state so inbound events stay belayed until the join
	// response is applied.
	let federation_lock = self
		.services
		.event_handler
		.mutex_federation
		.lock(room_id)
		.await;

	let state_lock = self.services.state.mutex.lock(room_id).await;

	(federation_lock, state_lock)
}

#[implement(Service)]
#[expect(clippy::too_many_arguments)]
#[tracing::instrument(
	name = "remote",
	level = "debug",
	skip_all,
	fields(?servers)
)]
async fn join_remote(
	&self,
	sender_user: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	servers: &[OwnedServerName],
	_federation_lock: RoomMutexGuard,
	state_lock: RoomMutexGuard,
	extra_content: Option<CanonicalJsonObject>,
) -> Result {
	if self.no_remote_server(servers) {
		return Err(self.serverless_refusal(room_id).await);
	}

	info!("Joining {room_id} over federation.");

	let (room_version_id, template, remote_server) = self
		.make_join_request(sender_user, room_id, servers)
		.await?;

	info!("make_join finished");

	let room_version_id = self.require_supported_remote_room_version(room_version_id)?;
	let room_version_rules = room_version_rules(&room_version_id)?;
	let (mut join_event, event_id, join_authorized_via_users_server) = self
		.create_join_event(
			room_id,
			sender_user,
			template,
			&room_version_id,
			reason,
			extra_content,
		)
		.await?;

	let response = self
		.execute_send_join(
			&remote_server,
			room_id,
			&event_id,
			join_event.clone(),
			&room_version_id,
		)
		.await?;

	let response = if response.members_omitted {
		let known = response.servers_in_room.as_deref();
		let full = self
			.fetch_omitted_state(&remote_server, room_id, &event_id, servers, known)
			.await?;

		complete_state(response, full)
	} else {
		response
	};

	if join_authorized_via_users_server.is_some() {
		merge_restricted_signature(
			&remote_server,
			&event_id,
			&room_version_id,
			&response,
			&mut join_event,
		)?;
	}

	let shortroomid = self
		.services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	info!(
		%room_id,
		%shortroomid,
		"Initialized room. Parsing join event..."
	);
	let (parsed_join_pdu, join_event) =
		parse_join(room_id, &event_id, join_event, &room_version_id, &room_version_rules)?;

	info!(
		events = response
			.state
			.len()
			.expected_add(response.auth_chain.len()),
		"Acquiring server signing keys for response events..."
	);
	self.services
		.server_keys
		.acquire_events_pubkeys(
			response
				.auth_chain
				.iter()
				.chain(response.state.iter()),
		)
		.await;

	let events = SendJoinEvents {
		auth_chain: &response.auth_chain,
		state: &response.state,
	};

	let state = self
		.ingest_send_join_events(room_id, &room_version_id, &room_version_rules, events)
		.await?;

	debug!("Running send_join auth check...");
	state_res::auth_check(
		&room_version_rules,
		&parsed_join_pdu,
		&*self.services.timeline,
		IdMapState { services: &self.services, ids: &state },
	)
	.and_then(async |outcome| outcome.into_result())
	.inspect_err(|e| error!(?e, "send_join auth check failed"))
	.boxed() // cold arm: remote-join auth check
	.await?;

	let _event = self
		.services
		.timeline
		.claim_event(&event_id)
		.await?;

	info!(
		event_id = %parsed_join_pdu.event_id,
		"Appending new room join event..."
	);

	self.append_remote_join(&parsed_join_pdu, join_event, state, &state_lock)
		.await?;

	info!("Set final room state for new room.");

	Ok(())
}

/// The error for a join with no remote server to ask and no frontier here.
///
/// A room this server holds no state for is not found. A room whose state is
/// stored but whose frontier is empty is damaged here rather than unknown, and
/// a failed read of its state is returned as it is.
#[implement(Service)]
async fn serverless_refusal(&self, room_id: &RoomId) -> Error {
	match self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
	{
		| Err(error) if !error.is_missing() => error,
		| Err(_) => err!(Request(NotFound(
			"Room is unknown to this server and no servers were provided to join it over \
			 federation."
		))),
		| Ok(_) => {
			let message = "no forward extremities to join on; join through a server in the room";
			let room_id = room_id.to_owned();

			err!(InconsistentRoomState(message, room_id))
		},
	}
}

#[implement(Service)]
fn require_supported_remote_room_version(
	&self,
	room_version_id: Option<RoomVersionId>,
) -> Result<RoomVersionId> {
	let Some(room_version_id) = room_version_id else {
		return Err!(BadServerResponse("Remote room version is not supported by tuwunel"));
	};

	self.services
		.config
		.require_supported_room_version(&room_version_id)?;

	Ok(room_version_id)
}

#[implement(Service)]
async fn execute_send_join(
	&self,
	remote_server: &OwnedServerName,
	room_id: &RoomId,
	event_id: &OwnedEventId,
	join_event: CanonicalJsonObject,
	room_version_id: &RoomVersionId,
) -> Result<RoomState> {
	let send_join_request = federation::membership::create_join_event::v2::Request {
		room_id: room_id.to_owned(),
		event_id: event_id.clone(),
		omit_members: true,
		pdu: self
			.services
			.federation
			.format_pdu_into(join_event, Some(room_version_id))
			.await,
	};

	info!("Asking {remote_server} for fast_join in room {room_id}");
	let response = self
		.services
		.federation
		.execute(remote_server, send_join_request)
		.await
		.inspect_err(|e| error!("send_join failed: {e}"))?
		.room_state;

	info!(
		fast_join = response.members_omitted,
		auth_chain = response.auth_chain.len(),
		state = response.state.len(),
		servers = response
			.servers_in_room
			.as_ref()
			.map(Vec::len)
			.unwrap_or(0),
		"send_join finished"
	);

	Ok(response)
}

#[implement(Service)]
async fn fetch_omitted_state(
	&self,
	remote_server: &OwnedServerName,
	room_id: &RoomId,
	event_id: &OwnedEventId,
	servers: &[OwnedServerName],
	servers_in_room: Option<&[String]>,
) -> Result<StateResponse> {
	let eligible = self.omitted_state_servers(remote_server, servers, servers_in_room);

	let candidates = self
		.services
		.federation
		.rank_candidates(eligible, WhenAllBackedOff::Attempt)
		.await;

	let mut last_error = Err!(BadServerResponse("No server provided omitted send_join state."));
	for server in candidates {
		info!("Asking {server} for state in room {room_id}");
		let request = StateRequest {
			room_id: room_id.to_owned(),
			event_id: event_id.clone(),
		};

		let result = self
			.services
			.federation
			.execute(&server, request)
			.await;

		match result {
			| Err(e) => {
				debug_warn!(?server, "state fetch failed: {e}");
				last_error = Err(e);
			},
			| Ok(full) => {
				info!(
					auth_chain = full.auth_chain.len(),
					state = full.pdus.len(),
					"state finished"
				);

				return Ok(full);
			},
		}
	}

	last_error
}

#[implement(Service)]
fn omitted_state_servers(
	&self,
	remote_server: &OwnedServerName,
	servers: &[OwnedServerName],
	servers_in_room: Option<&[String]>,
) -> Candidates {
	let extracted = servers_in_room
		.into_iter()
		.flatten()
		.filter_map(|server| OwnedServerName::parse(server.as_str()).ok());

	let limit = self
		.services
		.config
		.rooms
		.joins
		.max_make_join_per_attempt;

	let mut seen = BTreeSet::new();
	once(remote_server.clone())
		.chain(extracted)
		.chain(servers.iter().cloned())
		.filter(|server| !self.services.globals.server_is_ours(server))
		.filter(move |server| seen.insert(server.clone()))
		.take(limit)
		.collect()
}

/// Completes a send_join response whose members were omitted.
///
/// The state is replaced by the full one. The auth chains are joined, as either
/// may be the short one: send_join's covers only the reduced state, and some
/// residents walk the other from the requested event alone.
fn complete_state(
	mut response: RoomState,
	StateResponse { auth_chain, pdus }: StateResponse,
) -> RoomState {
	response.auth_chain.extend(auth_chain);
	response.state = pdus;
	response
}

fn parse_join(
	room_id: &RoomId,
	event_id: &EventId,
	event: CanonicalJsonObject,
	version: &RoomVersionId,
	rules: &RoomVersionRules,
) -> Result<(Pdu, CanonicalJsonObject)> {
	let wire = into_outgoing_federation(event, version);

	Pdu::from_object_federation(room_id, event_id, wire, rules)
}

fn merge_restricted_signature(
	remote_server: &OwnedServerName,
	event_id: &OwnedEventId,
	room_version_id: &RoomVersionId,
	response: &RoomState,
	join_event: &mut CanonicalJsonObject,
) -> Result {
	let Some(signed_raw) = &response.event else {
		return Ok(());
	};

	debug_info!(
		"There is a signed event with join_authorized_via_users_server. This room is probably \
		 using restricted joins. Adding signature to our event"
	);

	let (signed_event_id, signed_value) =
		gen_event_id_canonical_json(signed_raw, room_version_id).map_err(|e| {
			err!(Request(BadJson(warn!("Could not convert event to canonical JSON: {e}"))))
		})?;

	if signed_event_id != *event_id {
		return Err!(Request(BadJson(warn!(
			%signed_event_id, %event_id,
			"Server {remote_server} sent event with wrong event ID"
		))));
	}

	let signature = signed_value["signatures"]
		.as_object()
		.ok_or_else(|| {
			err!(BadServerResponse(warn!("Server {remote_server} sent invalid signatures type")))
		})
		.and_then(|e| {
			e.get(remote_server.as_str()).ok_or_else(|| {
				err!(BadServerResponse(warn!(
					"Server {remote_server} did not send its signature for a restricted room"
				)))
			})
		});

	match signature {
		| Ok(signature) => {
			join_event
				.get_mut("signatures")
				.expect("we created a valid pdu")
				.as_object_mut()
				.expect("we created a valid pdu")
				.insert(remote_server.as_str().into(), signature.clone());
		},
		| Err(e) => {
			warn!(
				"Server {remote_server} sent invalid signature in send_join signatures for \
				 event {signed_value:?}: {e:?}",
			);
		},
	}

	Ok(())
}

/// Commits a remote join with the room state its send_join response gave.
///
/// The response's state is saved ahead as the pre-join snapshot, being
/// addressed by its digest, its delta laid out on the room's snapshot read
/// under the lock. Its membership replay, the join's own state laid out on it
/// and the room's state pointer then commit in the join's write, so a failed
/// append or a crash installs none of the response's state without the join.
///
/// # Errors
///
/// A failed read of the room's state pointer or of the response's events, a
/// failed save of the pre-join snapshot, a failed preparation of a replayed
/// member or of the join's state, or the append's own error. The saved
/// snapshot and a remote member's stub may remain.
#[implement(Service)]
// size firewall: a cold path, kept out of the futures awaiting it, tests' included
#[boxed]
#[tracing::instrument(level = "debug", skip_all)]
async fn append_remote_join<'a>(
	&'a self,
	pdu: &'a Pdu,
	pdu_json: CanonicalJsonObject,
	state: HashMap<u64, OwnedEventId>,
	state_lock: &'a RoomMutexGuard,
) -> Result<RawPduId> {
	info!(events = state.len(), "Compressing state from send_join...");
	let compressed: CompressedState = self
		.services
		.state_compressor
		.compress_state_events(state.iter().map(|(ssk, eid)| (ssk, eid.borrow())))
		.try_collect()
		.await?;

	// The response's event IDs, as large as the room's state, before the write.
	drop(state);

	// The first transition's parent, and the pre-join snapshot's diff base.
	let committed = self
		.services
		.state
		.get_room_shortstatehash(&pdu.room_id)
		.map(NotFound::present)
		.await?;

	debug!("Saving compressed state...");
	let HashSetCompressStateEvent { shortstatehash: before, added, .. } = self
		.services
		.state_compressor
		.save_state_on(Arc::new(compressed), committed)
		.await?;

	let events = self.services.state.replay_events(&added).await?;

	// On a first join the whole response's state, released before the write.
	drop(added);

	let join = self
		.prepare_join_state(pdu, committed, before, &events)
		.await?;

	debug!(state_hash = ?before, "Appending the join over the response's state...");
	self.services
		.timeline
		.append_join_pdu(pdu, pdu_json, once(pdu.event_id.borrow()), join, state_lock)
		.await
}

/// Prepares a remote join's two transitions on the pre-join snapshot `before`.
///
/// The replay leaves out the joiner, whose join applies once, at its own count;
/// push's view of the replayed members still counts the joiner's cell. Every
/// read precedes the join's first count.
///
/// # Errors
///
/// The first failed read a replayed transition depends on, a remote member's
/// stub not created, or a failure to lay out the join's state.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn prepare_join_state<'a>(
	&self,
	pdu: &'a Pdu,
	committed: Option<ShortStateHash>,
	before: ShortStateHash,
	events: &'a Events,
) -> Result<JoinState<'a>> {
	let state = &self.services.state;

	// A join's state key is its sender.
	let joiner = Some(&*pdu.sender);
	let replay = state
		.prepare_replay(&pdu.room_id, events, joiner)
		.await?;

	let joins = state.replay_joins(&replay, events, joiner).await;
	let local = state.prepare_local_state_on(pdu, before).await?;

	Ok(JoinState { committed, before, local, replay, joins })
}

#[implement(Service)]
#[tracing::instrument(name = "local", level = "debug", skip_all)]
async fn join_local(
	&self,
	sender_user: &UserId,
	room_id: &RoomId,
	reason: Option<String>,
	servers: &[OwnedServerName],
	state_lock: RoomMutexGuard,
	extra_content: Option<CanonicalJsonObject>,
) -> Result {
	debug_info!("We can join locally");

	let join_rules_event_content = self
		.services
		.state_accessor
		.room_state_get_content::<RoomJoinRulesEventContent>(
			room_id,
			&StateEventType::RoomJoinRules,
			"",
		)
		.await;

	let restriction_rooms = match join_rules_event_content {
		| Ok(RoomJoinRulesEventContent {
			join_rule: JoinRule::Restricted(restricted) | JoinRule::KnockRestricted(restricted),
		}) => restricted
			.allow
			.into_iter()
			.filter_map(|a| match a {
				| AllowRule::RoomMembership(r) => Some(r.room_id),
				| _ => None,
			})
			.collect(),
		| _ => Vec::new(),
	};

	let is_joined_restricted_rooms = self
		.services
		.state_cache
		.is_joined_any(sender_user, restriction_rooms.iter().map(AsRef::as_ref))
		.await;

	let join_authorized_via_users_server = is_joined_restricted_rooms
		.then_async(async || {
			self.services
				.state_cache
				.local_users_in_room(room_id)
				.filter(|user| {
					self.services.state_accessor.user_can_invite(
						room_id,
						user,
						sender_user,
						&state_lock,
					)
				})
				.map(ToOwned::to_owned)
				.boxed() // Unpin for next
				.next()
				.await
		})
		.map(Option::flatten)
		.await;

	let content = RoomMemberEventContent {
		reason: reason.clone(),
		join_authorized_via_users_server,
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	let content = self
		.merged_join_content(sender_user, content, extra_content.as_ref())
		.await?;

	let pdu_builder = PduBuilder {
		event_type: StateEventType::RoomMember.into(),
		content: to_raw_value(&content).map(Into::into)?,
		state_key: Some(sender_user.to_string().into()),
		..Default::default()
	};

	// Try normal join first
	let Err(error) = self
		.services
		.timeline
		.build_and_append_pdu(pdu_builder, sender_user, room_id, &state_lock)
		.await
	else {
		return Ok(());
	};

	if restriction_rooms.is_empty() && self.no_remote_server(servers) {
		return Err(error);
	}

	warn!(
		"We couldn't do the join locally, maybe federation can help to satisfy the restricted \
		 join requirements"
	);

	// Drop before the federation fallback: handle_incoming_pdu re-acquires
	// the same per-room state mutex while ingesting prev_events; deadlock.
	drop(state_lock);
	let (federation_lock, state_lock) = self.lock_join_remote(room_id).await;

	self.check_room_ban(sender_user, room_id).await?;
	drop(state_lock);

	let Ok((room_version_id, template, remote_server)) = self
		.make_join_request(sender_user, room_id, servers)
		.await
	else {
		return Err(error);
	};

	let room_version_id = self.require_supported_remote_room_version(room_version_id)?;
	let (join_event, event_id, authoriser) = self
		.create_join_event(
			room_id,
			sender_user,
			template,
			&room_version_id,
			reason,
			extra_content,
		)
		.await?;

	if !self.fallback_authoriser_allowed(authoriser) {
		return Err(error);
	}

	let send_join_response = self
		.execute_send_join(&remote_server, room_id, &event_id, join_event, &room_version_id)
		.await?;

	let Some(signed_raw) = send_join_response.event else {
		return Err(error);
	};

	let (signed_event_id, signed_value) =
		gen_event_id_canonical_json(&signed_raw, &room_version_id).map_err(|e| {
			err!(Request(BadJson(warn!("Could not convert event to canonical JSON: {e}"))))
		})?;

	if signed_event_id != event_id {
		return Err!(Request(BadJson(warn!(
			%signed_event_id, %event_id, "Server {remote_server} sent event with wrong event ID"
		))));
	}

	self.services
		.event_handler
		.handle_incoming_pdu(&remote_server, room_id, &signed_event_id, signed_value, true)
		.await?
		.ok_or_else(|| {
			err!(Request(InvalidParam("Signed join was not accepted as a timeline event.")))
		})?;

	drop(federation_lock);

	Ok(())
}

/// A fallback can obtain remote authority, but cannot grant local authority.
///
/// A remote template naming one of this server's users would stand in for
/// local authority that the failed local attempt never established, so the
/// caller keeps that attempt's error instead. The authoriser is taken by value
/// so the caller holds no copy across the send_join round trip.
#[implement(Service)]
fn fallback_authoriser_allowed(&self, authoriser: Option<OwnedUserId>) -> bool {
	authoriser.is_none_or(|user| !self.services.globals.user_is_local(&user))
}

#[implement(Service)]
#[tracing::instrument(name = "make_join", level = "debug", skip_all)]
async fn create_join_event(
	&self,
	room_id: &RoomId,
	sender_user: &UserId,
	template: CanonicalJsonObject,
	room_version_id: &RoomVersionId,
	reason: Option<String>,
	extra_content: Option<CanonicalJsonObject>,
) -> Result<(CanonicalJsonObject, OwnedEventId, Option<OwnedUserId>)> {
	let room_version_rules = room_version_rules(room_version_id)?;
	let join_authorized_via_users_server = room_version_rules
		.authorization
		.restricted_join_rule
		.then(|| template.get("content"))
		.flatten()
		.and_then(|s| {
			s.as_object()?
				.get("join_authorised_via_users_server")
		})
		.and_then(|s| OwnedUserId::try_from(s.as_str().unwrap_or_default()).ok());

	let content = RoomMemberEventContent {
		reason,
		join_authorized_via_users_server: join_authorized_via_users_server.clone(),
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	let content = self
		.merged_join_content(sender_user, content, extra_content.as_ref())
		.await?;

	let origin_server_ts = millis_since_unix_epoch().try_into()?;
	let event = self.member_event(template, content, origin_server_ts, room_id, sender_user);
	let (event, event_id) = self.signed_event(event, room_version_id)?;

	check_fields(&event, &room_version_rules.event_format)?;

	Ok((event, event_id, join_authorized_via_users_server))
}

// The server's fields win the merge, and client keys only fill the gaps.
fn merge_member_content(
	max_bytes: usize,
	content: RoomMemberEventContent,
	extra_content: Option<&CanonicalJsonObject>,
) -> Result<CanonicalJsonValue> {
	// The server's name and avatar win the merge, so only client values are bounded.
	let bound_name = content.displayname.is_none();
	let bound_avatar = content.avatar_url.is_none();
	let server = to_canonical_value(content)?;

	let Some(extra_content) = extra_content else {
		return Ok(server);
	};

	let CanonicalJsonValue::Object(server) = server else {
		return Ok(server);
	};

	// Server-owned keys are dropped here too, so no caller can set them.
	let extra: BTreeMap<&str, &CanonicalJsonValue> = extra_content
		.iter()
		.filter(|(key, _)| !is_reserved_join_key(key))
		.map(|(key, value)| (key.as_str(), value))
		.collect();

	let displayname = bound_string(&extra, "displayname", bound_name)?;
	let avatar_url = bound_string(&extra, "avatar_url", bound_avatar)?;

	check_member_content(max_bytes, serialized_len(&extra)?, displayname, avatar_url)?;

	let merged = extra
		.into_iter()
		.fold(server, |mut merged, (key, value)| {
			if !merged.contains_key(key) {
				merged.insert(key.into(), value.clone());
			}

			merged
		});

	Ok(CanonicalJsonValue::Object(merged))
}

/// Whether a client's `/join` key is one the server owns.
///
/// A client value under such a key is dropped, never merged into the member
/// event the server builds.
#[must_use]
pub fn is_reserved_join_key(key: &str) -> bool { RESERVED_JOIN_KEYS.contains(&key) }

// A remote join sends the merged content as it is, so a non-string cannot pass here.
fn bound_string<'a>(
	extra: &BTreeMap<&str, &'a CanonicalJsonValue>,
	key: &str,
	bound: bool,
) -> Result<Option<&'a str>> {
	extra
		.get(key)
		.copied()
		.filter(|value| bound && !matches!(value, CanonicalJsonValue::Null))
		.map(|value| {
			value
				.as_str()
				.ok_or_else(|| err!(Request(BadJson("{key} must be a string."))))
		})
		.transpose()
}

#[implement(Service)]
#[tracing::instrument(
	name = "make_join",
	level = "debug",
	skip_all,
	fields(?servers)
)]
async fn make_join_request(
	&self,
	sender_user: &UserId,
	room_id: &RoomId,
	servers: &[OwnedServerName],
) -> Result<MadeJoin> {
	let mut made_join = Err!(BadServerResponse("No server available to assist in joining."));

	let mut make_join_counter: usize = 0;
	let mut incompatible_room_version_count: usize = 0;

	for remote_server in servers {
		if self
			.services
			.globals
			.server_is_ours(remote_server)
		{
			continue;
		}
		info!("Asking {remote_server} for make_join ({make_join_counter})");
		let make_join_response = self
			.services
			.federation
			.execute(remote_server, federation::membership::prepare_join_event::v1::Request {
				room_id: room_id.to_owned(),
				user_id: sender_user.to_owned(),
				ver: self
					.services
					.config
					.supported_room_versions()
					.map(at!(0))
					.collect(),
			})
			.and_then(|response| {
				let answer = (response.room_version, &*response.event);
				let membership = &MembershipState::Join;

				ready(checked_answer(answer, remote_server, room_id, sender_user, membership))
			})
			.await;

		trace!("make_join response: {make_join_response:?}");
		make_join_counter = make_join_counter.saturating_add(1);

		if let Err(ref e) = make_join_response {
			if matches!(
				e.kind(),
				ErrorKind::IncompatibleRoomVersion { .. } | ErrorKind::UnsupportedRoomVersion
			) {
				incompatible_room_version_count =
					incompatible_room_version_count.saturating_add(1);
			}

			if incompatible_room_version_count > 15 {
				info!(
					"15 servers have responded with M_INCOMPATIBLE_ROOM_VERSION or \
					 M_UNSUPPORTED_ROOM_VERSION, assuming that tuwunel does not support the \
					 room version {room_id}: {e}"
				);

				return make_join_response;
			}

			let max_attempts = self
				.services
				.config
				.rooms
				.joins
				.max_make_join_per_attempt;

			if make_join_counter >= max_attempts {
				warn!(?remote_server, "last make_join failure reason: {e}");
				warn!(
					"{max_attempts} servers failed to provide valid make_join response, \
					 assuming no server can assist in joining."
				);

				return Err!(BadServerResponse("No server available to assist in joining."));
			}
		}

		made_join = make_join_response;

		if made_join.is_ok() {
			break;
		}
	}

	made_join
}

pub(super) async fn get_servers_for_room(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	orig_room_id: Option<&RoomOrAliasId>,
	via: &[OwnedServerName],
) -> Result<Vec<OwnedServerName>> {
	// add invited vias
	let additional_servers = services
		.state_cache
		.servers_invite_via(room_id)
		.collect::<Vec<_>>();

	let invite_state = services
		.state_cache
		.invite_state(user_id, room_id)
		.map(Result::unwrap_or_default);

	let (additional_servers, invite_state) = join(additional_servers, invite_state).await;

	let mut servers = Vec::from(via);
	shuffle(&mut servers);

	// Strict via: an explicit remote server in via must not be padded with
	// the room owner, otherwise failover-probe semantics break.
	let has_remote_via = via
		.iter()
		.any(|s| !services.globals.server_is_ours(s));

	if !has_remote_via {
		if let Some(server_name) = room_id.server_name() {
			servers.insert(0, server_name.to_owned());
		}

		if let Some(orig_room_id) = orig_room_id
			&& let Some(orig_server_name) = orig_room_id.server_name()
		{
			servers.insert(0, orig_server_name.to_owned());
		}
	}

	let extend_and_shuffle = |mut servers: Vec<OwnedServerName>| {
		servers.extend(
			invite_state
				.iter()
				.filter_map(|event| event.get_field("sender").ok().flatten())
				.filter_map(|sender: &str| UserId::parse(sender).ok())
				.map(|user| user.server_name().to_owned()),
		);

		shuffle(&mut servers);
		servers
	};

	let additional_servers = extend_and_shuffle(additional_servers);

	servers.extend_from_slice(&additional_servers);

	// 1. (room alias server)?
	// 2. (room id server)?
	// 3. shuffle [via query + resolve servers]?
	// 4. shuffle [invited via, inviters servers]?
	debug!(?servers);

	// dedup preserving order
	let mut set = HashSet::new();
	servers.retain(|x| set.insert(x.clone()));
	debug!(?servers);

	// sort deprioritized servers last
	if !servers.is_empty() {
		for i in 0..servers.len() {
			if services
				.server
				.config
				.rooms
				.joins
				.deprioritize_servers
				.is_match(servers[i].host())
			{
				let server = servers.remove(i);
				servers.push(server);
			}
		}
	}

	debug_info!(?servers);
	Ok(servers)
}

#[cfg(test)]
mod tests;
