use axum::extract::State;
use ruma::{
	UInt,
	api::federation::directory::{get_public_rooms, get_public_rooms_filtered},
	directory::Filter,
	uint,
};
use tuwunel_api_client::get_public_rooms_filtered_helper;
use tuwunel_core::{Err, Result, err};

use crate::{ClientIp, Ruma};

/// # `POST /_matrix/federation/v1/publicRooms`
///
/// Lists the public rooms on this server.
#[tracing::instrument(name = "publicrooms", level = "debug", skip_all, fields(%client))]
pub(crate) async fn get_public_rooms_filtered_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<get_public_rooms_filtered::v1::Request>,
) -> Result<get_public_rooms_filtered::v1::Response> {
	if !services
		.server
		.config
		.directory
		.rooms
		.allow_over_federation
	{
		return Err!(Request(Forbidden("Room directory is not public")));
	}

	let response = get_public_rooms_filtered_helper(
		&services,
		None,
		body.limit,
		body.since.as_deref(),
		&body.filter,
		&body.room_network,
	)
	.await
	.map_err(|_| err!(Request(Unknown("Failed to return this server's public room list."))))?;

	Ok(get_public_rooms_filtered::v1::Response {
		chunk: response.chunk,
		prev_batch: response.prev_batch,
		next_batch: response.next_batch,
		total_room_count_estimate: response.total_room_count_estimate,
	})
}

/// # `GET /_matrix/federation/v1/publicRooms`
///
/// Lists the public rooms on this server.
///
/// A request without a limit, or with a limit of zero, is given all of them.
#[tracing::instrument(name = "publicrooms", level = "debug", skip_all, fields(%client))]
pub(crate) async fn get_public_rooms_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<get_public_rooms::v1::Request>,
) -> Result<get_public_rooms::v1::Response> {
	if !services
		.config
		.directory
		.rooms
		.allow_over_federation
	{
		return Err!(Request(Forbidden("Room directory is not public")));
	}

	let limit = body
		.limit
		.filter(|&limit| limit > uint!(0))
		.unwrap_or(UInt::MAX);

	let response = get_public_rooms_filtered_helper(
		&services,
		None,
		Some(limit),
		body.since.as_deref(),
		&Filter::default(),
		&body.room_network,
	)
	.await
	.map_err(|_| err!(Request(Unknown("Failed to return this server's public room list."))))?;

	Ok(get_public_rooms::v1::Response {
		chunk: response.chunk,
		prev_batch: response.prev_batch,
		next_batch: response.next_batch,
		total_room_count_estimate: response.total_room_count_estimate,
	})
}
