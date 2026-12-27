use std::collections::{BTreeMap, HashMap, HashSet};

use axum::extract::State;
use futures::{
	FutureExt, StreamExt, TryFutureExt,
	future::{join, join3, join4, join5},
};
use ruma::{
	DeviceId, OwnedRoomId, OwnedUserId, UserId,
	api::client::{
		filter::FilterDefinition,
		sync::{
			sync_events,
			sync_events::{
				DeviceLists,
				v3::{
					Filter, GlobalAccountData, InviteState, InvitedRoom, JoinedRoom, KnockState,
					KnockedRoom, Presence, Response, Rooms, ToDevice,
				},
			},
		},
	},
	events::presence::{PresenceEvent, PresenceEventContent},
	serde::Raw,
};
use tokio::time::timeout_at;
use tuwunel_core::{
	Result, at,
	debug::INFO_SPAN_LEVEL,
	error::inspect_log,
	trace,
	utils::{
		BoolExt, IterStream, ReadyExt, TryFutureExtExt,
		option::OptionExt,
		stream::{BroadbandExt, Tools},
	},
};
use tuwunel_matrix::event::Matches;
use tuwunel_service::{Services, presence::Ping, sync::RoomWakes, users::InviteFilter};

use super::{
	super::{
		invite_permitted, listable, profiles::collect as collect_profiles, share_encrypted_room,
	},
	Params, StateAfter,
	account_data::collect_global as collect_global_account_data,
	ephemeral::shows_any as shows_ephemeral,
	joined::load_room as load_joined_room,
	left::collect_rooms as collect_left_rooms,
	log_future_since,
};
use crate::{
	ClientIp, RumaInline,
	utils::{normalize_profile_fields, sync_deadline},
};

const PRESENCE: &str = "m.presence";

type PresenceUpdates = HashMap<OwnedUserId, PresenceEventContent>;

/// # `GET /_matrix/client/r0/sync`
///
/// Synchronize the client's state with the latest state on the server.
///
/// - This endpoint takes a `since` parameter which should be the `next_batch`
///   value from a previous request for incremental syncs.
///
/// Calling this endpoint without a `since` parameter returns:
/// - Some of the most recent events of each timeline
/// - Notification counts for each room
/// - Joined and invited member counts, heroes
/// - All state events
///
/// Calling this endpoint with a `since` parameter from a previous `next_batch`
/// returns: For joined rooms:
/// - Some of the most recent events of each timeline that happened after since
/// - If user joined the room after since: All state events (unless lazy loading
///   is activated) and all device list updates in that room
/// - If the user was already in the room: A list of all events that are in the
///   state now, but were not in the state at `since`
/// - If the state we send contains a member event: Joined and invited member
///   counts, heroes
/// - Device list updates that happened after `since`
/// - If there are events in the timeline we send or the user send updated his
///   read mark: Notification counts
/// - EDUs that are active now (read receipts, typing updates, presence)
/// - TODO: Allow multiple sync streams to support Pantalaimon
///
/// For invited rooms:
/// - If the user was invited after `since`: A subset of the state of the room
///   at the point of the invite
///
/// For left rooms:
/// - If the user left after `since`: `prev_batch` token, empty state (TODO:
///   subset of the state at the point of the leave)
#[tracing::instrument(
	target = "tuwunel_api_client::sync::v3",
	name = "sync",
	level = "debug",
	skip_all,
	fields(
		user_id = %body.sender_user(),
		device_id = %body.sender_device.as_deref().map_or("<no device>", |x| x.as_str()),
    )
)]
pub(crate) async fn sync_events_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: RumaInline<sync_events::v3::Request>,
) -> Result<Response> {
	let sender_user = body.sender_user();
	let sender_device = body.sender_device.as_deref();

	let filter = body
		.body
		.filter
		.as_ref()
		.map_async(async |filter| match filter {
			| Filter::FilterDefinition(filter) => filter.clone(),
			| Filter::FilterId(filter_id) => services
				.users
				.get_filter(sender_user, filter_id)
				.await
				.unwrap_or_default(),
		});

	let filter = filter.map(Option::unwrap_or_default);
	let full_state = body.body.full_state;
	let set_presence = &body.body.set_presence;
	let state_after =
		StateAfter::from((body.body.use_state_after, body.body.use_state_after_unstable));

	let ping = Ping {
		device_id: body.sender_device.as_deref(),
		client_ip: Some(client),
		new_state: Some(set_presence),
		appservice: body.appservice_info.as_ref(),
	};

	let ping_presence = services
		.presence
		.maybe_ping_presence(sender_user, ping)
		.inspect_err(inspect_log)
		.ok();

	// Record user as actively syncing for push suppression heuristic.
	let note_sync = services
		.presence
		.note_sync(sender_user, body.appservice_info.as_ref());

	let (filter, ..) = join3(filter, ping_presence, note_sync).await;

	services
		.profile
		.check_requested_fields(&filter.profile_fields.ids)?;

	let filter = normalize_profile_fields(filter);

	let mut since = body
		.body
		.since
		.as_deref()
		.map(|since| since.parse().unwrap_or(0));

	let stop_at = sync_deadline(&services, body.body.timeout);

	let first_sync = since.unwrap_or(0).eq(&0);

	// A first sync serves the rules that events are judged by.
	if first_sync {
		services
			.account_data
			.refresh_push_rules(sender_user)
			.await;
	}

	// Presence goes out with these wakes, having none of its own.
	let wakes =
		match shows_ephemeral(&filter.room.ephemeral) || shows_presence(&services, &filter) {
			| true => RoomWakes::All,
			| false => RoomWakes::NoEphemeral,
		};

	loop {
		let watch_rooms = services
			.state_cache
			.rooms_joined(sender_user)
			.chain(services.state_cache.rooms_invited(sender_user));

		let watchers = services
			.sync
			.watch(sender_user, sender_device, watch_rooms, wakes)
			.await;

		let next_batch = services.globals.wait_pending().await?;
		if since.is_some_and(|since| since > next_batch) {
			log_future_since(since, next_batch);
			since = Some(next_batch);
		}

		if since.is_none_or(|since| since < next_batch) || full_state {
			let response = build_sync_events(Params {
				services: &services,
				requester: body.requester(),
				since: since.unwrap_or(0),
				profile_since: since,
				next_batch,
				full_state,
				state_after,
				filter: &filter,
			})
			.await?;

			let empty = response.rooms.is_empty()
				&& response.presence.is_empty()
				&& response.account_data.is_empty()
				&& response.device_lists.is_empty()
				&& response.to_device.is_empty()
				&& response.users.is_empty();

			// The client needs its position before it can wait for anything.
			if !empty || full_state || first_sync {
				return Ok(response);
			}
		}

		// Wait for activity
		if timeout_at(stop_at, watchers).await.is_err() || services.server.is_stopping() {
			let response =
				build_empty_response(&services, sender_user, sender_device, next_batch).await;

			trace!(target: "tuwunel_api_client::sync::v3", ?since, next_batch, "empty response");
			return Ok(response);
		}

		trace!(target: "tuwunel_api_client::sync::v3",
			?since,
			last_batch = ?next_batch,
			count = ?services.globals.pending_count(),
			stop_at = ?stop_at,
			"notified by watcher"
		);

		since = Some(next_batch);
	}
}

/// Returns whether this sync can carry presence.
///
/// The filter's `limit` is left out, since the client would never get what it
/// cut off.
fn shows_presence(services: &Services, filter: &FilterDefinition) -> bool {
	let filter = &filter.presence;

	services.config.presence.allow_local
		&& filter.matches(PRESENCE)
		&& filter
			.senders
			.as_ref()
			.is_none_or(|senders| !senders.is_empty())
}

async fn build_empty_response(
	services: &Services,
	sender_user: &UserId,
	sender_device: Option<&DeviceId>,
	next_batch: u64,
) -> Response {
	let device_one_time_keys_count = sender_device.map_async(|sender_device| {
		services
			.users
			.count_one_time_keys(sender_user, sender_device)
	});

	let device_unused_fallback_key_types = sender_device.map_async(|sender_device| {
		services
			.users
			.unused_fallback_key_algorithms(sender_user, sender_device)
			.collect::<Vec<_>>()
	});

	let (device_one_time_keys_count, device_unused_fallback_key_types) =
		join(device_one_time_keys_count, device_unused_fallback_key_types).await;

	Response {
		device_one_time_keys_count: device_one_time_keys_count.unwrap_or_default(),
		device_unused_fallback_key_types,
		..Response::new(next_batch.to_string())
	}
}

#[tracing::instrument(
	target = "tuwunel_api_client::sync::v3",
	name = "build",
	level = INFO_SPAN_LEVEL,
	skip_all,
	fields(
		since = ?profile_since,
		%next_batch,
		count = ?services.globals.pending_count(),
    )
)]
async fn build_sync_events(
	params @ Params {
		services,
		requester,
		since,
		profile_since,
		next_batch,
		filter,
		..
	}: Params<'_>,
) -> Result<Response> {
	let sender_user = requester.user_id;
	let sender_device = requester.device_id;

	// MSC4155: a stored invite whose sender the recipient ignores or blocks is
	// withheld here, and relaxing the configuration re-exposes it.
	let invite_filter = services.users.invite_filter(sender_user).await;

	let joined_rooms = collect_joined_rooms(params);
	let left_rooms = collect_left_rooms(params);

	let invited_rooms =
		collect_invited_rooms(services, sender_user, since, next_batch, filter, &invite_filter);

	let knocked_rooms = collect_knocked_rooms(services, sender_user, since, next_batch, filter);

	let presence_updates = shows_presence(services, filter).then_async(|| {
		process_presence_updates(services, since, next_batch, sender_user, filter)
	});

	let account_data = collect_global_account_data(params);

	let keys_changed = services
		.users
		.keys_changed(sender_user, since, Some(next_batch))
		.map(ToOwned::to_owned)
		.collect::<HashSet<_>>();

	let to_device_events = sender_device.map_async(|sender_device| {
		services
			.users
			.get_to_device_events(sender_user, sender_device, Some(since), Some(next_batch))
			.map(at!(1))
			.collect::<Vec<_>>()
	});

	let device_one_time_keys_count = sender_device.map_async(|sender_device| {
		services
			.users
			.count_one_time_keys(sender_user, sender_device)
	});

	let device_unused_fallback_key_types = sender_device.map_async(|sender_device| {
		services
			.users
			.unused_fallback_key_algorithms(sender_user, sender_device)
			.collect::<Vec<_>>()
	});

	// Remove all to-device events the device received *last time*
	let remove_to_device_events = sender_device.map_async(|sender_device| {
		services
			.users
			.remove_to_device_events(sender_user, sender_device, since)
	});

	let (
		account_data,
		keys_changed,
		presence_updates,
		(_, to_device_events, device_one_time_keys_count, device_unused_fallback_key_types),
		(
			(joined_rooms, mut device_list_updates, left_encrypted_users),
			left_rooms,
			invited_rooms,
			knocked_rooms,
		),
	) = join5(
		account_data,
		keys_changed,
		presence_updates,
		join4(
			remove_to_device_events,
			to_device_events,
			device_one_time_keys_count,
			device_unused_fallback_key_types,
		),
		join4(joined_rooms, left_rooms, invited_rooms, knocked_rooms),
	)
	.boxed() // size firewall
	.await;

	device_list_updates.extend(keys_changed);

	let rooms = Rooms {
		leave: left_rooms,
		join: joined_rooms,
		invite: invited_rooms,
		knock: knocked_rooms,
	};

	// The profile reads and the left-device fan-out both pend on the pool.
	let (device_list_left, users) = join(
		collect_device_list_left(services, sender_user, left_encrypted_users),
		collect_profiles(services, sender_user, profile_since, next_batch, filter, &rooms),
	)
	.await;

	let presence_events = build_presence_events(presence_updates);
	let changed = device_list_updates
		.into_iter()
		.filter(|user_id| listable(services, user_id))
		.collect();

	let device_lists = DeviceLists { left: device_list_left, changed };

	let to_device = ToDevice {
		events: to_device_events.unwrap_or_default(),
	};

	Ok(Response {
		account_data: GlobalAccountData { events: account_data },
		device_lists,
		device_one_time_keys_count: device_one_time_keys_count.unwrap_or_default(),
		device_unused_fallback_key_types,
		next_batch: next_batch.to_string(),
		presence: Presence { events: presence_events },
		rooms,
		to_device,
		users: users?,
	})
}

fn collect_joined_rooms(
	params @ Params { services, requester, filter, .. }: Params<'_>,
) -> impl Future<
	Output = (BTreeMap<OwnedRoomId, JoinedRoom>, HashSet<OwnedUserId>, HashSet<OwnedUserId>),
> + Send
+ '_ {
	services
		.state_cache
		.rooms_joined(requester.user_id)
		.ready_filter(|&room_id| filter.room.matches(room_id))
		.map(ToOwned::to_owned)
		.broad_filter_map(move |room_id| {
			load_joined_room(params, room_id.clone())
				.map_ok(move |(joined_room, dlu, jeu)| (room_id, joined_room, dlu, jeu))
				.ok()
		})
		.ready_fold(
			(BTreeMap::new(), HashSet::new(), HashSet::new()),
			|(mut joined_rooms, mut device_list_updates, mut left_encrypted_users),
			 (room_id, joined_room, dlu, leu)| {
				device_list_updates.extend(dlu);
				left_encrypted_users.extend(leu);
				if !joined_room.is_empty() {
					joined_rooms.insert(room_id, joined_room);
				}

				(joined_rooms, device_list_updates, left_encrypted_users)
			},
		)
}

async fn collect_invited_rooms<'a>(
	services: &'a Services,
	sender_user: &'a UserId,
	since: u64,
	next_batch: u64,
	filter: &'a FilterDefinition,
	invite_filter: &'a InviteFilter,
) -> BTreeMap<OwnedRoomId, InvitedRoom> {
	services
		.state_cache
		.rooms_invited_state(sender_user)
		.ready_filter(|(room_id, _)| filter.room.matches(room_id))
		.ready_filter(|(room_id, invite_state)| {
			invite_permitted(sender_user, room_id, invite_filter, invite_state)
		})
		.fold_default(async |mut invited_rooms: BTreeMap<_, _>, (room_id, invite_state)| {
			let invite_count = services
				.state_cache
				.get_invite_count(&room_id, sender_user)
				.await
				.ok();

			// Invited before last sync
			if Some(since) >= invite_count || Some(next_batch) < invite_count {
				return invited_rooms;
			}

			let invited_room = InvitedRoom {
				invite_state: InviteState { events: invite_state },
			};

			invited_rooms.insert(room_id, invited_room);
			invited_rooms
		})
		.await
}

async fn collect_knocked_rooms<'a>(
	services: &'a Services,
	sender_user: &'a UserId,
	since: u64,
	next_batch: u64,
	filter: &'a FilterDefinition,
) -> BTreeMap<OwnedRoomId, KnockedRoom> {
	services
		.state_cache
		.rooms_knocked_state(sender_user)
		.ready_filter(|(room_id, _)| filter.room.matches(room_id))
		.fold_default(async |mut knocked_rooms: BTreeMap<_, _>, (room_id, knock_state)| {
			let knock_count = services
				.state_cache
				.get_knock_count(&room_id, sender_user)
				.await
				.ok();

			// Knocked before last sync; or after the cutoff for this sync
			if Some(since) >= knock_count || Some(next_batch) < knock_count {
				return knocked_rooms;
			}

			let knocked_room = KnockedRoom {
				knock_state: KnockState { events: knock_state },
			};

			knocked_rooms.insert(room_id, knocked_room);
			knocked_rooms
		})
		.await
}

fn collect_device_list_left<'a>(
	services: &'a Services,
	sender_user: &'a UserId,
	left_encrypted_users: HashSet<OwnedUserId>,
) -> impl Future<Output = Vec<OwnedUserId>> + Send + 'a {
	left_encrypted_users
		.into_iter()
		.filter(|user_id| listable(services, user_id))
		.stream()
		.broad_filter_map(async |user_id: OwnedUserId| {
			share_encrypted_room(services, sender_user, &user_id)
				.await
				.is_false()
				.then_some(user_id)
		})
		.collect()
}

fn build_presence_events(presence_updates: Option<PresenceUpdates>) -> Vec<Raw<PresenceEvent>> {
	presence_updates
		.into_iter()
		.flat_map(IntoIterator::into_iter)
		.map(|(sender, content)| PresenceEvent { content, sender })
		.map(|ref event| Raw::new(event))
		.filter_map(Result::ok)
		.collect()
}

#[tracing::instrument(
	target = "tuwunel_api_client::sync::v3",
	name = "presence",
	level = "debug",
	skip_all
)]
async fn process_presence_updates(
	services: &Services,
	since: u64,
	next_batch: u64,
	syncing_user: &UserId,
	filter: &FilterDefinition,
) -> PresenceUpdates {
	services
		.presence
		.presence_since(since, Some(next_batch))
		.ready_filter(|&(user_id, ..)| filter.presence.matches(user_id))
		.filter(|(user_id, ..)| {
			services
				.state_cache
				.user_sees_user(syncing_user, user_id)
		})
		.filter_map(|(user_id, _, presence_bytes)| {
			services
				.presence
				.from_json_bytes_to_event(presence_bytes, user_id)
				.map_ok(move |event| (user_id, event))
				.ok()
		})
		.map(|(user_id, event)| (user_id.to_owned(), event.content))
		.collect()
		.await
}
