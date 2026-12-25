use axum::extract::State;
use ruma::api::client::thirdparty::{
	get_location_for_protocol,
	get_location_for_room_alias::{self, v3::Response as AliasResponse},
	get_protocol, get_protocols, get_user_for_protocol,
	get_user_for_user_id::{self, v3::Response as UserIdResponse},
};
use tuwunel_core::{Err, Result, err};

use crate::Ruma;

/// # `GET /_matrix/client/v3/thirdparty/protocols`
///
/// Fetches the third-party network protocols advertised by registered
/// appservices. Bridges are queried only for protocols named in their
/// registration, and overlapping declarations are combined under one protocol
/// id.
pub(crate) async fn get_protocols_route(
	State(services): State<crate::State>,
	_body: Ruma<get_protocols::v3::Request>,
) -> Result<get_protocols::v3::Response> {
	let protocols = services
		.appservice
		.thirdparty_protocols(None)
		.await;

	Ok(get_protocols::v3::Response { protocols })
}

/// # `GET /_matrix/client/v3/thirdparty/protocol/{protocol}`
///
/// Fetches metadata from every appservice declaring the requested protocol.
/// The route returns `M_NOT_FOUND` when no registered bridge advertises it or
/// none of the declaring bridges returns a successfully decoded response.
pub(crate) async fn get_protocol_route(
	State(services): State<crate::State>,
	body: Ruma<get_protocol::v3::Request>,
) -> Result<get_protocol::v3::Response> {
	let protocol = services
		.appservice
		.thirdparty_protocols(Some(body.protocol.as_str()))
		.await
		.remove(&body.protocol)
		.ok_or_else(|| err!(Request(NotFound("Unknown protocol."))))?;

	Ok(get_protocol::v3::Response { protocol })
}

/// # `GET /_matrix/client/v3/thirdparty/user/{protocol}`
///
/// Looks up third-party users through every appservice declaring `protocol`.
///
/// Query fields are forwarded without the client's access token, and one
/// bridge's failure does not discard results supplied by another. The route
/// returns `M_NOT_FOUND` when no bridge finds a user.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn get_user_for_protocol_route(
	State(services): State<crate::State>,
	body: Ruma<get_user_for_protocol::v3::Request>,
) -> Result<get_user_for_protocol::v3::Response> {
	let users = services
		.appservice
		.thirdparty_users(&body.protocol, &body.fields)
		.await;

	refuse_empty(&users, "No third-party user was found.")?;

	Ok(get_user_for_protocol::v3::Response { users })
}

/// # `GET /_matrix/client/v3/thirdparty/location/{protocol}`
///
/// Looks up third-party locations on a protocol via the registered appservices.
///
/// Successful bridge responses retain appservice-id order and the order of the
/// locations within each response. The route returns `M_NOT_FOUND` when no
/// bridge finds a location.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn get_location_for_protocol_route(
	State(services): State<crate::State>,
	body: Ruma<get_location_for_protocol::v3::Request>,
) -> Result<get_location_for_protocol::v3::Response> {
	let locations = services
		.appservice
		.thirdparty_locations(&body.protocol, &body.fields)
		.await;

	refuse_empty(&locations, "No portal room was found.")?;

	Ok(get_location_for_protocol::v3::Response { locations })
}

/// # `GET /_matrix/client/v3/thirdparty/user`
///
/// Looks up the third-party users a Matrix user stands for.
///
/// Only the bridges that declare a protocol and claim the user in their
/// namespace are asked, and the route returns `M_NOT_FOUND` when none of them
/// knows the user.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn get_user_for_user_id_route(
	State(services): State<crate::State>,
	body: Ruma<get_user_for_user_id::v3::Request>,
) -> Result<get_user_for_user_id::v3::Response> {
	let users = services
		.appservice
		.thirdparty_users_of(&body.userid)
		.await;

	refuse_empty(&users, "The user stands for no third-party user.")?;

	Ok(UserIdResponse { users })
}

/// # `GET /_matrix/client/v3/thirdparty/location`
///
/// Looks up the third-party locations a room alias leads to.
///
/// Only the bridges that declare a protocol and claim the alias in their
/// namespace are asked, and the route returns `M_NOT_FOUND` when none of them
/// knows the alias.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn get_location_for_room_alias_route(
	State(services): State<crate::State>,
	body: Ruma<get_location_for_room_alias::v3::Request>,
) -> Result<get_location_for_room_alias::v3::Response> {
	let locations = services
		.appservice
		.thirdparty_locations_of(&body.alias)
		.await;

	refuse_empty(&locations, "The room alias leads to no third-party location.")?;

	Ok(AliasResponse { locations })
}

fn refuse_empty<T>(found: &[T], message: &'static str) -> Result {
	if found.is_empty() {
		return Err!(Request(NotFound("{message}")));
	}

	Ok(())
}
