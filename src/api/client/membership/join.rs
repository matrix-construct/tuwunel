use std::{convert::identity, time::Duration};

use axum::extract::State;
use futures::{StreamExt, TryStreamExt, stream::iter};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, RoomId,
	api::client::membership::{join_room_by_id, join_room_by_id_or_alias},
};
use tokio::time::Instant;
use tuwunel_core::{Result, debug_warn, err, utils::BoolExt, warn};
use tuwunel_service::{
	Services,
	federation::is_peer_refusal,
	membership::{Join, is_reserved_join_key},
};

use super::banned_room_check;
use crate::{ClientIp, Ruma};

/// How long after the first round began another may still begin.
///
/// A round that has begun is not cut short.
const ROUNDS_LIMIT: Duration = Duration::from_secs(30);

/// # `POST /_matrix/client/r0/rooms/{roomId}/join`
///
/// Tries to join the sender user into a room.
///
/// - If the server knowns about this room: creates the join event and does auth
///   rules locally
/// - If the server does not know about the room: asks other servers over
///   federation
#[tracing::instrument(skip_all, fields(%client), name = "join")]
pub(crate) async fn join_room_by_id_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<join_room_by_id::v3::Request>,
) -> Result<join_room_by_id::v3::Response> {
	let sender_user = body.sender_user();

	let room_id: &RoomId = &body.room_id;

	banned_room_check(&services, sender_user, room_id, None, client).await?;

	let extra_content = extra_member_content(body.json_body.as_ref())?;

	services
		.membership
		.check_extra_content(sender_user, room_id, extra_content.as_ref())
		.await?;

	let join = || Join {
		sender_user,
		room_id,
		orig_room_id: None,
		reason: body.reason.clone(),
		servers: &[],
		is_appservice: body.appservice_info.is_some(),
		extra_content: extra_content.as_ref(),
	};

	join_in_rounds(&services, join).await?;

	Ok(join_room_by_id::v3::Response { room_id: room_id.to_owned() })
}

/// # `POST /_matrix/client/r0/join/{roomIdOrAlias}`
///
/// Tries to join the sender user into a room.
///
/// - If the server knowns about this room: creates the join event and does auth
///   rules locally
/// - If the server does not know about the room: use the server name query
///   param if specified. if not specified, asks other servers over federation
///   via room alias server name and room ID server name
#[tracing::instrument(skip_all, fields(%client), name = "join")]
pub(crate) async fn join_room_by_id_or_alias_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<join_room_by_id_or_alias::v3::Request>,
) -> Result<join_room_by_id_or_alias::v3::Response> {
	let sender_user = body.sender_user();
	let appservice_info = &body.appservice_info;

	let (room_id, servers) = services
		.alias
		.maybe_resolve_with_servers(&body.room_id_or_alias, Some(&body.via))
		.await?;

	banned_room_check(&services, sender_user, &room_id, Some(&body.room_id_or_alias), client)
		.await?;

	let extra_content = extra_member_content(body.json_body.as_ref())?;

	services
		.membership
		.check_extra_content(sender_user, &room_id, extra_content.as_ref())
		.await?;

	let join = || Join {
		sender_user,
		room_id: &room_id,
		orig_room_id: Some(&body.room_id_or_alias),
		reason: body.reason.clone(),
		servers: &servers,
		is_appservice: appservice_info.is_some(),
		extra_content: extra_content.as_ref(),
	};

	join_in_rounds(&services, join).await?;

	Ok(join_room_by_id_or_alias::v3::Response { room_id: room_id.clone() })
}

/// Joins the room, starting over when no server could help.
///
/// A further round asks the same servers again, so none is made once a server
/// has refused the user, or when the last one took long enough that the client
/// might stop waiting.
#[tracing::instrument(level = "debug", skip_all)]
async fn join_in_rounds<'a, New>(services: &Services, join: New) -> Result
where
	New: Fn() -> Join<'a> + Send + Sync,
{
	let began = Instant::now();
	let rounds = services
		.config
		.rooms
		.joins
		.max_attempts_per_request;

	let round = async || services.membership.join(join()).await;
	let first = round().await;

	// The fold goes on past an error and stops at an answer, so the two trade places.
	iter(1..rounds)
		.map(Ok)
		.try_fold(first, async |outcome, _| match outcome {
			| Err(error) if !is_peer_refusal(&error) && began.elapsed() < ROUNDS_LIMIT => {
				debug_warn!(%error, "No server could assist in joining. Trying again.");

				Ok(round().await)
			},
			| outcome => Err(outcome),
		})
		.await
		.unwrap_or_else(identity)
		.inspect_err(|error| match error {
			| error if is_peer_refusal(error) =>
				debug_warn!(%error, "A server refused the join."),
			| error => warn!(%error, "Giving up on joining for this request."),
		})
}

/// Returns the request's content for the join event, without the keys the
/// client must not set.
///
/// The router leaves out a body that is not canonical JSON, and an event cannot
/// hold it, so the join is refused rather than sent without what it asked for.
fn extra_member_content(
	json_body: Option<&CanonicalJsonValue>,
) -> Result<Option<CanonicalJsonObject>> {
	let json_body = json_body
		.ok_or_else(|| err!(Request(BadJson("The request body is not canonical JSON."))))?;

	let CanonicalJsonValue::Object(object) = json_body else {
		return Ok(None);
	};

	let extra: CanonicalJsonObject = object
		.iter()
		.filter(|(key, _)| !is_reserved_join_key(key))
		.map(|(key, value)| (key.clone(), value.clone()))
		.collect();

	let extra = extra.is_empty().is_false().then_some(extra);

	Ok(extra)
}
