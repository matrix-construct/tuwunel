use std::cmp;

use axum::extract::State;
use futures::{
	FutureExt, StreamExt, TryFutureExt,
	future::{join, join4, join5},
};
use ruma::{
	OwnedRoomAliasId, OwnedRoomId, RoomAliasId, RoomId, ServerName, UInt, UserId,
	api::{
		client::{
			directory::{
				get_public_rooms,
				get_public_rooms_filtered::{self, v3::Response as FilteredResponse},
				get_room_visibility, set_room_visibility,
			},
			room,
		},
		federation::directory::get_public_rooms_filtered::v1::Request as RemoteRequest,
	},
	directory::{Filter, PublicRoomsChunk, RoomNetwork, RoomTypeFilter},
	events::StateEventType,
	uint,
};
use tuwunel_core::{
	Err, Error, Result, err, info,
	utils::{
		TryFutureExtExt,
		math::{Expected, usize_from_ruma_bounded},
		stream::{IterStream, ReadyExt, WidebandExt},
	},
	warn,
};
use tuwunel_matrix::Event;
use tuwunel_service::Services;

use crate::{ClientIp, Ruma, utils::sender_is_guest};

const DEFAULT_LIMIT: usize = 100;

/// # `POST /_matrix/client/v3/publicRooms`
///
/// Lists the public rooms on this server.
///
/// - Rooms are ordered by the number of joined members
#[tracing::instrument(skip_all, fields(%client), name = "publicrooms")]
pub(crate) async fn get_public_rooms_filtered_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<get_public_rooms_filtered::v3::Request>,
) -> Result<get_public_rooms_filtered::v3::Response> {
	check_server_banned(&services, body.server.as_deref())?;

	get_public_rooms_filtered_helper(
		&services,
		body.server.as_deref(),
		body.limit,
		body.since.as_deref(),
		&body.filter,
		&body.room_network,
	)
	.map_err(|e| mask_remote_failure(&services, body.server.as_deref(), e))
	.await
}

/// # `GET /_matrix/client/v3/publicRooms`
///
/// Lists the public rooms on this server.
///
/// - Rooms are ordered by the number of joined members
#[tracing::instrument(skip_all, fields(%client), name = "publicrooms")]
pub(crate) async fn get_public_rooms_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<get_public_rooms::v3::Request>,
) -> Result<get_public_rooms::v3::Response> {
	check_server_banned(&services, body.server.as_deref())?;

	let response = get_public_rooms_filtered_helper(
		&services,
		body.server.as_deref(),
		body.limit,
		body.since.as_deref(),
		&Filter::default(),
		&RoomNetwork::Matrix,
	)
	.map_err(|e| mask_remote_failure(&services, body.server.as_deref(), e))
	.await?;

	Ok(get_public_rooms::v3::Response {
		chunk: response.chunk,
		prev_batch: response.prev_batch,
		next_batch: response.next_batch,
		total_room_count_estimate: response.total_room_count_estimate,
	})
}

/// # `PUT /_matrix/client/r0/directory/list/room/{roomId}`
///
/// Sets the visibility of a given room in the room directory.
#[tracing::instrument(skip_all, fields(%client), name = "room_directory")]
pub(crate) async fn set_room_visibility_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<set_room_visibility::v3::Request>,
) -> Result<set_room_visibility::v3::Response> {
	let sender_user = body.sender_user();

	if !services.metadata.exists(&body.room_id).await {
		// Return 404 if the room doesn't exist
		return Err!(Request(NotFound("Room not found")));
	}

	if sender_is_guest(&services, &body).await {
		return Err!(Request(Forbidden("Guests cannot publish to room directories")));
	}

	if !user_can_publish_room(&services, sender_user, &body.room_id).await? {
		return Err!(Request(Forbidden("User is not allowed to publish this room")));
	}

	match &body.visibility {
		| room::Visibility::Public => {
			if services.server.config.directory.rooms.lockdown
				&& !services.admin.user_is_admin(sender_user).await
				&& body.appservice_info.is_none()
			{
				info!(
					%sender_user,
					room_id = %body.room_id,
					"Non-admin user tried to publish a room to the directory while \
					 directory.rooms.lockdown is enabled"
				);

				services
					.admin
					.notify_loud(&format!(
						"Non-admin user {sender_user} tried to publish {0} to the room \
						 directory while \"directory.rooms.lockdown\" is enabled",
						body.room_id
					))
					.await;

				return Err!(Request(Forbidden(
					"Publishing rooms to the room directory is not allowed",
				)));
			}

			services
				.antispam
				.user_may_publish_room(sender_user, &body.room_id)
				.await?;

			// Preserve the alias the room was published under.
			let published_alias = services
				.directory
				.published_alias(&body.room_id)
				.await
				.ok();

			services
				.directory
				.set_public(&body.room_id, published_alias.as_deref());

			services
				.admin
				.notify_loud(&format!(
					"{sender_user} made {} public to the room directory",
					body.room_id
				))
				.await;

			info!("{sender_user} made {0} public to the room directory", body.room_id);
		},
		| room::Visibility::Private => services.directory.set_not_public(&body.room_id),
		| _ => {
			return Err!(Request(InvalidParam("Room visibility type is not supported.",)));
		},
	}

	Ok(set_room_visibility::v3::Response {})
}

/// # `GET /_matrix/client/r0/directory/list/room/{roomId}`
///
/// Gets the visibility of a given room in the room directory.
pub(crate) async fn get_room_visibility_route(
	State(services): State<crate::State>,
	body: Ruma<get_room_visibility::v3::Request>,
) -> Result<get_room_visibility::v3::Response> {
	if !services.metadata.exists(&body.room_id).await {
		// Return 404 if the room doesn't exist
		return Err!(Request(NotFound("Room not found")));
	}

	Ok(get_room_visibility::v3::Response {
		visibility: if services
			.directory
			.is_public_room(&body.room_id)
			.await
		{
			room::Visibility::Public
		} else {
			room::Visibility::Private
		},
	})
}

/// Lists public rooms matching the requested filter.
///
/// A remote server is queried when specified; otherwise the local directory is
/// used. A local query with a zero or absent `limit` takes a page of 100, as
/// Synapse does, and one for a bridge's network finds no room.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn get_public_rooms_filtered_helper(
	services: &Services,
	server: Option<&ServerName>,
	limit: Option<UInt>,
	since: Option<&str>,
	filter: &Filter,
	network: &RoomNetwork,
) -> Result<get_public_rooms_filtered::v3::Response> {
	if let Some(other_server) = remote_server(services, server) {
		let request = RemoteRequest {
			limit,
			since: since.map(ToOwned::to_owned),
			filter: Filter {
				generic_search_term: filter.generic_search_term.clone(),
				room_types: filter.room_types.clone(),
			},
			room_network: network.clone(),
		};

		let response = services
			.federation
			.execute_lookup(other_server, request, None)
			.await?;

		return Ok(get_public_rooms_filtered::v3::Response {
			chunk: response.chunk,
			prev_batch: response.prev_batch,
			next_batch: response.next_batch,
			total_room_count_estimate: response.total_room_count_estimate,
		});
	}

	let limit = limit
		.filter(|&limit| limit > uint!(0))
		.map_or(DEFAULT_LIMIT, |limit| usize_from_ruma_bounded(limit, usize::MAX, usize::MAX));

	let (num_since, limit) = since
		.map(|since| page_bounds(since, limit))
		.transpose()?
		.unwrap_or((0, limit));

	// No bridge can publish a room here, so its network lists none.
	if matches!(network, RoomNetwork::ThirdParty(_)) {
		return Ok(FilteredResponse {
			total_room_count_estimate: Some(uint!(0)),
			..Default::default()
		});
	}

	let search_term = filter
		.generic_search_term
		.as_deref()
		.map(str::to_lowercase);

	let search_room_id = filter
		.generic_search_term
		.as_deref()
		.filter(|_| {
			services
				.config
				.directory
				.rooms
				.allow_public_search_by_id
		})
		.filter(|s| s.starts_with('!'))
		.filter(|s| s.len() > 5); // require some characters to limit scope.

	let meta_public_rooms = search_room_id
		.filter(|_| {
			services
				.config
				.directory
				.rooms
				.allow_unlisted_search_by_id
		})
		.map(|prefix| services.metadata.public_ids_prefix(prefix))
		.into_iter()
		.stream()
		.flatten();

	let mut all_rooms: Vec<PublicRoomsChunk> = services
		.directory
		.public_rooms()
		.map(ToOwned::to_owned)
		.chain(meta_public_rooms)
		.wide_then(|room_id| public_rooms_chunk(services, room_id))
		.ready_filter_map(|chunk| {
			if !filter.room_types.is_empty()
				&& !filter
					.room_types
					.contains(&RoomTypeFilter::from(chunk.room_type.clone()))
			{
				return None;
			}

			if let Some(query) = search_room_id
				&& chunk.room_id.as_str().contains(query)
			{
				return Some(chunk);
			}

			if let Some(query) = search_term.as_deref() {
				if let Some(name) = &chunk.name
					&& name.as_str().to_lowercase().contains(query)
				{
					return Some(chunk);
				}

				if let Some(topic) = &chunk.topic
					&& topic.to_lowercase().contains(query)
				{
					return Some(chunk);
				}

				if let Some(canonical_alias) = &chunk.canonical_alias
					&& canonical_alias
						.as_str()
						.to_lowercase()
						.contains(query)
				{
					return Some(chunk);
				}

				return None;
			}

			// No search term
			Some(chunk)
		})
		// We need to collect all, so we can sort by member count
		.collect()
		.await;

	all_rooms.sort_by_key(|r| cmp::Reverse(r.num_joined_members));

	let total_room_count_estimate = UInt::try_from(all_rooms.len())
		.unwrap_or_else(|_| uint!(0))
		.into();

	let chunk: Vec<_> = all_rooms
		.into_iter()
		.skip(num_since)
		.take(limit)
		.collect();

	let prev_batch = num_since.ne(&0).then(|| format!("p{num_since}"));

	let next_batch = chunk
		.len()
		.ge(&limit)
		.then(|| format!("n{}", num_since.expected_add(limit)));

	Ok(get_public_rooms_filtered::v3::Response {
		chunk,
		prev_batch,
		next_batch,
		total_room_count_estimate,
	})
}

/// Returns the starting offset of the page a token names and its room limit.
///
/// A backward token holds the start of the page being left, so the page before
/// it ends there, however large the limit is.
fn page_bounds(since: &str, limit: usize) -> Result<(usize, usize)> {
	let invalid = || err!(Request(InvalidParam("Invalid `since` token.")));
	let (direction, offset) = since.split_at_checked(1).ok_or_else(invalid)?;
	let offset: usize = offset.parse().map_err(|_| invalid())?;

	match direction {
		| "n" => Ok((offset, limit)),
		| "p" => Ok((offset.saturating_sub(limit), offset.min(limit))),
		| _ => Err(invalid()),
	}
}

/// Checks whether a user may change the room's listing in the room directory.
///
/// The user must be joined to the room and hold the power to send its history
/// visibility event; where the power levels cannot be read, only the room's
/// creator may.
async fn user_can_publish_room(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
) -> Result<bool> {
	if !services
		.state_cache
		.try_is_joined(user_id, room_id)
		.await?
	{
		return Ok(false);
	}

	match services
		.state_accessor
		.get_power_levels(room_id)
		.await
	{
		| Ok(power_levels) =>
			Ok(power_levels.user_can_send_state(user_id, StateEventType::RoomHistoryVisibility)),
		| _ => {
			match services
				.state_accessor
				.room_state_get(room_id, &StateEventType::RoomCreate, "")
				.await
			{
				| Ok(event) => Ok(event.sender() == user_id),
				| _ => Err!(Request(Forbidden("User is not allowed to publish this room"))),
			}
		},
	}
}

async fn public_rooms_chunk(services: &Services, room_id: OwnedRoomId) -> PublicRoomsChunk {
	let name = services.state_accessor.get_name(&room_id).ok();

	let room_type = services
		.state_accessor
		.get_room_type(&room_id)
		.ok();

	let canonical_alias = directory_alias(services, &room_id);

	let avatar_url = services
		.state_accessor
		.get_avatar(&room_id)
		.map_ok(|content| content.url)
		.ok();

	let topic = services
		.state_accessor
		.get_room_topic(&room_id)
		.ok();

	let world_readable = services
		.state_accessor
		.is_world_readable(&room_id);

	let join_rule = services
		.state_accessor
		.get_join_rules(&room_id)
		.map(|join_rule| join_rule.kind());

	let guest_can_join = services.state_accessor.guest_can_join(&room_id);

	let num_joined_members = services
		.state_cache
		.room_joined_count(&room_id)
		.map(|x| {
			x.ok()
				.and_then(|x| x.try_into().ok())
				.unwrap_or_else(|| uint!(0))
		});

	let (
		(avatar_url, canonical_alias, guest_can_join, join_rule, name),
		(num_joined_members, room_type, topic, world_readable),
	) = join(
		join5(avatar_url, canonical_alias, guest_can_join, join_rule, name),
		join4(num_joined_members, room_type, topic, world_readable),
	)
	.boxed() // size firewall
	.await;

	PublicRoomsChunk {
		avatar_url: avatar_url.flatten(),
		canonical_alias,
		guest_can_join,
		join_rule,
		name,
		num_joined_members,
		room_id,
		room_type,
		topic,
		world_readable,
	}
}

/// Alias for the room's directory entry: the alias it was published under
/// while it still resolves to the room, else the room's canonical alias.
async fn directory_alias(services: &Services, room_id: &RoomId) -> Option<OwnedRoomAliasId> {
	if let Ok(alias) = services.directory.published_alias(room_id).await
		&& alias_resolves_to(services, &alias, room_id).await
	{
		return Some(alias);
	}

	let alias = services
		.state_accessor
		.get_canonical_alias(room_id)
		.await
		.ok()?;

	alias_resolves_to(services, &alias, room_id)
		.await
		.then_some(alias)
}

async fn alias_resolves_to(services: &Services, alias: &RoomAliasId, room_id: &RoomId) -> bool {
	services.globals.alias_is_local(alias)
		&& services
			.alias
			.resolve_local_alias(alias)
			.await
			.is_ok_and(|resolved| resolved == room_id)
}

fn check_server_banned(services: &Services, server: Option<&ServerName>) -> Result {
	let Some(server) = server else {
		return Ok(());
	};

	if services
		.config
		.directory
		.rooms
		.forbidden_remote_server_names
		.is_match(server.host())
		|| services
			.config
			.is_forbidden_remote_server_name(server)
	{
		return Err!(Request(Forbidden("Server is banned on this homeserver.")));
	}

	Ok(())
}

/// Masks a remote directory failure behind a generic gateway error.
///
/// The remote chooses its own error, so forwarding one verbatim lets a third
/// party pick what our client sees. A query served locally contacts nobody, so
/// its error is returned unchanged rather than relabelled as an upstream
/// failure.
fn mask_remote_failure(services: &Services, server: Option<&ServerName>, error: Error) -> Error {
	let Some(server) = remote_server(services, server) else {
		return error;
	};

	warn!(%server, %error, "Failed to query remote public rooms directory");

	err!(Request(ConnectionFailed("Unable to query the remote public rooms directory.")))
}

/// The server a directory query is routed to, when that server is not us.
///
/// Routing the query and masking its failure both read this, so the set of
/// requests that reach a third party cannot drift from the set whose errors are
/// masked.
fn remote_server<'a>(
	services: &Services,
	server: Option<&'a ServerName>,
) -> Option<&'a ServerName> {
	server.filter(|server| !services.globals.server_is_ours(server))
}
