use axum::extract::State;
use futures::{FutureExt, StreamExt, future::join};
use ruma::{
	OwnedServerName, RoomId, UserId,
	api::{
		client::room::get_summary::{self, v1::Response},
		federation::space::get_hierarchy,
	},
	events::room::member::MembershipState,
	room::{JoinRuleSummary, RoomSummary},
};
use tuwunel_core::{
	Err, Error, Result, debug_warn, err, trace,
	utils::{BoolExt, FutureBoolExt, IterStream, future::TryExtExt, option::OptionExt},
};
use tuwunel_service::{
	Services,
	federation::feds::{Fault, Opts, OutcomeExt, Record},
};

use crate::{ClientIp, RumaInline, RumaResponse};

/// # `GET /_matrix/client/unstable/im.nheko.summary/rooms/{roomIdOrAlias}/summary`
///
/// Returns a short description of the state of a room.
///
/// This is the "wrong" endpoint that some implementations/clients may use
/// according to the MSC. Request and response bodies are the same as
/// `get_room_summary`.
///
/// An implementation of [MSC3266](https://github.com/matrix-org/matrix-spec-proposals/pull/3266)
pub(crate) async fn get_room_summary_legacy(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: RumaInline<get_summary::v1::Request>,
) -> Result<RumaResponse<Response>> {
	get_room_summary(State(services), ClientIp(client), body)
		.await
		.map(RumaResponse)
}

/// # `GET /_matrix/client/unstable/im.nheko.summary/summary/{roomIdOrAlias}`
///
/// Returns a short description of the state of a room.
///
/// An implementation of [MSC3266](https://github.com/matrix-org/matrix-spec-proposals/pull/3266)
#[tracing::instrument(skip_all, fields(%client), name = "room_summary")]
pub(crate) async fn get_room_summary(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: RumaInline<get_summary::v1::Request>,
) -> Result<Response> {
	let (room_id, servers) = services
		.alias
		.maybe_resolve_with_servers(&body.room_id_or_alias, Some(&body.via))
		.await?;

	if services.metadata.is_banned(&room_id).await {
		return Err!(Request(Forbidden("This room is banned on this homeserver.")));
	}

	room_summary_response(&services, &room_id, &servers, body.sender_user.as_deref()).await
}

async fn room_summary_response(
	services: &Services,
	room_id: &RoomId,
	servers: &[OwnedServerName],
	sender_user: Option<&UserId>,
) -> Result<Response> {
	if services.state_cache.resident(room_id).await {
		return local_room_summary_response(services, room_id, sender_user)
			.boxed() // size firewall
			.await;
	}

	let summary =
		remote_room_summary_hierarchy_response(services, room_id, servers, sender_user).await?;

	let membership = sender_user
		.map_async(|sender_user| pending_membership(services, room_id, sender_user))
		.await;

	Ok(Response { summary, membership })
}

/// The requester's membership in a room this server has no members in.
///
/// Only an invite or a knock can be pending there; anyone else has left it, or
/// was never in it, which a summary shows alike.
#[tracing::instrument(level = "debug", skip_all)]
async fn pending_membership(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
) -> MembershipState {
	let state_cache = &services.state_cache;

	match () {
		| () if state_cache.is_invited(sender_user, room_id).await => MembershipState::Invite,
		| () if state_cache.is_knocked(sender_user, room_id).await => MembershipState::Knock,
		| () => MembershipState::Leave,
	}
}

async fn local_room_summary_response(
	services: &Services,
	room_id: &RoomId,
	sender_user: Option<&UserId>,
) -> Result<Response> {
	trace!(?sender_user, ?room_id, "Sending local room summary response");
	let join_rule = services.state_accessor.get_join_rules(room_id);

	let world_readable = services.state_accessor.is_world_readable(room_id);

	let (join_rule, world_readable) = join(join_rule, world_readable).await;

	trace!(?join_rule, world_readable, "Room summary access");
	user_can_see_summary(
		services,
		room_id,
		&join_rule.clone().into(),
		world_readable,
		join_rule.allowed_room_ids(),
		sender_user,
	)
	.await?;

	let summary = services
		.spaces
		.room_summary(room_id, join_rule.into(), world_readable);

	let membership = sender_user.map_async(|sender_user| {
		services
			.state_accessor
			.get_member(room_id, sender_user)
			.map_ok_or(MembershipState::Leave, |content| content.membership)
	});

	let (summary, membership) = join(summary, membership).await;

	Ok(Response { summary, membership })
}

/// used by MSC3266 to fetch a room's info if we do not know about it
async fn remote_room_summary_hierarchy_response(
	services: &Services,
	room_id: &RoomId,
	servers: &[OwnedServerName],
	sender_user: Option<&UserId>,
) -> Result<RoomSummary> {
	trace!(?sender_user, ?servers, ?room_id, "Sending remote room summary response");
	services.config.require_federation()?;

	if services.metadata.is_disabled(room_id).await {
		return Err!(Request(Forbidden(
			"Federation of room {room_id} is currently disabled on this server."
		)));
	}

	if servers.is_empty() {
		return Err(not_accessible());
	}

	let request = get_hierarchy::v1::Request::new(room_id.to_owned());
	let opts = Opts {
		record: Record::Contribute,
		..Default::default()
	};
	let acceptable = |response: &get_hierarchy::v1::Response| {
		trace!(?response, "federation response");
		let returned_room_id = &response.room.summary.room_id;
		let accepted = returned_room_id == room_id;

		if !accepted {
			debug_warn!(
				%returned_room_id,
				requested_room_id = %room_id,
				"federation room hierarchy response did not match request"
			);
		}

		accepted
	};

	let response = services
		.federation
		.fanout_to(servers.iter().cloned().stream(), move |_| request.clone(), opts)
		.inspect(|outcome| match &outcome.result {
			| Ok(_) => {},
			| Err(Fault::Error(e)) => {
				debug_warn!(?e, "Failed to fetch room hierarchy over federation");
			},
			| Err(fault) => {
				debug_warn!(?fault, "Failed to fetch room hierarchy over federation");
			},
		})
		.first_acceptable(acceptable)
		.await;

	let Some((_, response)) = response else {
		return Err(not_accessible());
	};

	let room = response.room;
	let summary = &room.summary;

	user_can_see_summary(
		services,
		room_id,
		&summary.join_rule,
		summary.world_readable,
		summary.join_rule.allowed_room_ids(),
		sender_user,
	)
	.await
	.map(|()| room.summary)
}

/// The one refusal for an unknown room and for one hidden from the caller.
///
/// Neither its status nor its text may tell the two apart, since a caller
/// without access must not learn that the room exists (MSC3266).
fn not_accessible() -> Error { err!(Request(NotFound("Room not found or not accessible."))) }

async fn user_can_see_summary<'a, I>(
	services: &Services,
	room_id: &RoomId,
	join_rule: &JoinRuleSummary,
	world_readable: bool,
	allowed_room_ids: I,
	sender_user: Option<&UserId>,
) -> Result
where
	I: Iterator<Item = &'a RoomId> + Send,
{
	let is_public_room = matches!(
		join_rule,
		JoinRuleSummary::Public | JoinRuleSummary::Knock | JoinRuleSummary::KnockRestricted(_)
	);

	if is_public_room || world_readable {
		return Ok(());
	}

	let sender_user = sender_user.ok_or_else(not_accessible)?;

	// The summary shows the room as it is now, which a former member may not see.
	let is_invited = services
		.state_cache
		.is_invited(sender_user, room_id);

	let user_can_peek = services
		.state_accessor
		.user_can_peek(sender_user, room_id);

	let user_in_allowed_restricted_room = services
		.state_cache
		.is_joined_any(sender_user, allowed_room_ids);

	// The allowed-room scan trails; any cheaper check can admit first.
	let can_see = is_invited.or2(user_can_peek, user_in_allowed_restricted_room);

	BoolExt::ok_or_else(can_see.await, not_accessible)
}
