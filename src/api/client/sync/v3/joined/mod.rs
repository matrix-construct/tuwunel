use std::collections::{BTreeMap, HashSet};

use futures::{
	FutureExt, StreamExt, TryFutureExt,
	future::{join, join3, join4},
};
use itertools::Itertools;
use ruma::{
	EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UInt, UserId,
	api::client::{
		filter::FilterDefinition,
		sync::sync_events::{
			UnreadNotificationsCount,
			v3::{
				Ephemeral, JoinedRoom, RoomAccountData, RoomSummary, StateEvents, Sticky,
				Timeline,
			},
		},
	},
	events::{
		AnyRawAccountDataEvent, AnyRoomAccountDataEvent, AnySyncEphemeralRoomEvent,
		AnySyncStateEvent, AnySyncTimelineEvent, StateEventType,
		TimelineEventType::*,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	serde::Raw,
};
use tuwunel_core::{
	Error, Result, at,
	error::inspect_debug_log,
	extract_variant, is_equal_to, pair_of, ref_at,
	utils::{
		BoolExt, IterStream, ReadyExt, TryFutureExtExt, future::OptionFutureExt,
		math::ruma_from_u64, option::OptionExt, result::MapExpect, stream::WidebandExt,
	},
	warn,
};
use tuwunel_matrix::{
	Event,
	event::{Matches, TypeExt, trim_event_fields},
	pdu::{PduCount, PduEvent, Requester},
};
use tuwunel_service::{
	Services,
	rooms::{read_receipt::PrivateReadEvents, short::ShortStateHash},
};

use self::notifications::{
	GateInputs, Gates as NotificationGates, assemble_threads as assemble_thread_notifications,
	assemble_unread as assemble_unread_notifications,
	compute_gates as compute_notification_gates, count_futures as notification_count_futures,
	in_window, send_thread_counts,
};
use super::{
	super::{
		TimelineQuery, TimelineWindow, load_timeline, strip_state_unsigned, timeline_prev_batch,
	},
	Params, StateAfter, StateChangeParams, StateChanges,
	state::{
		UserMetadata, calculate_state_changes, gather_room_metadata, gather_user_metadata,
		typings_event_for_user,
	},
};
use crate::{ignored_filter, is_empty_account_data_event, with_membership};

pub(super) mod notifications;

pub(super) struct RoomMetadata {
	pub(super) since_shortstatehash: Option<ShortStateHash>,
	pub(super) horizon_shortstatehash: Option<ShortStateHash>,
	pub(super) current_shortstatehash: Option<ShortStateHash>,
	pub(super) receipt_events: Vec<(OwnedUserId, Raw<AnySyncEphemeralRoomEvent>)>,
	pub(super) encrypted_room: Option<bool>,
	pub(super) joined_since_last_sync: bool,
	pub(super) sticky_pdus: Vec<(PduCount, PduEvent)>,
	pub(super) now: u64,
}

struct BuildJoinedRoom {
	receipt_events: Vec<(OwnedUserId, Raw<AnySyncEphemeralRoomEvent>)>,
	typing_events: Vec<Raw<AnySyncEphemeralRoomEvent>>,
	private_read_events: Option<PrivateReadEvents>,
	state_events: Vec<Raw<AnySyncStateEvent>>,
	account_data_events: Vec<Raw<AnyRoomAccountDataEvent>>,
	room_events: Vec<PduEvent>,
	sticky_events: Vec<Raw<AnySyncTimelineEvent>>,
	heroes: Option<Vec<OwnedUserId>>,
	joined_member_count: Option<u64>,
	invited_member_count: Option<u64>,
	unread_notifications: UnreadNotificationsCount,
	state_after: StateAfter,
	limited: bool,
	joined_since_last_sync: bool,
	prev_batch: Option<PduCount>,
}

struct FinalizeJoinedRoom<'a, S, F, W> {
	services: &'a Services,
	requester: Requester<'a>,
	room_id: &'a RoomId,
	filter: &'a FilterDefinition,
	state_events: S,
	aggregates: JoinAggregates,
	sticky_pdus: Vec<(PduCount, PduEvent)>,
	receipt_events: Vec<(OwnedUserId, Raw<AnySyncEphemeralRoomEvent>)>,
	heroes: Option<Vec<OwnedUserId>>,
	joined_member_count: Option<u64>,
	invited_member_count: Option<u64>,
	thread_last_reads: Option<&'a BTreeMap<OwnedEventId, u64>>,
	send_notification_count_filter: F,
	flags: FinalizeJoinFlags,
	in_window: W,
	prev_batch: Option<PduCount>,
}

pub(super) type ThreadCounts = BTreeMap<OwnedEventId, (u64, u64)>;

struct LoadAggregates<'a> {
	services: &'a Services,
	requester: Requester<'a>,
	room_id: &'a RoomId,
	state_events: &'a [PduEvent],
	timeline_pdus: Vec<(PduCount, PduEvent)>,
	joined_sender_member: Option<PduEvent>,
	encrypted: bool,
	initial: bool,
	joined_since_last_sync: bool,
	since: u64,
	next_batch: u64,
	last_privateread_update: u64,
	send_notification_counts: bool,
	filter: &'a FilterDefinition,
}

struct JoinAggregates {
	room_events: Vec<PduEvent>,
	account_data_events: Vec<Raw<AnyRoomAccountDataEvent>>,
	typing_events: Vec<Raw<AnySyncEphemeralRoomEvent>>,
	private_read_events: Option<PrivateReadEvents>,
	notification_count: Option<UInt>,
	highlight_count: Option<UInt>,
	thread_counts: Option<ThreadCounts>,
	device_list_updates: HashSet<OwnedUserId>,
	left_encrypted_users: HashSet<OwnedUserId>,
}

#[derive(Clone, Copy)]
struct FinalizeJoinFlags {
	encrypted: bool,
	full_state: bool,
	state_after: StateAfter,
	limited: bool,
	joined_since_last_sync: bool,
	initial: bool,
	now: u64,
}

#[tracing::instrument(
	target = "tuwunel_api_client::sync::v3",
	name = "joined",
	level = "debug",
	skip_all,
	fields(
		room_id = ?room_id,
	),
)]
pub(super) async fn load_room(
	params @ Params {
		services,
		requester,
		since,
		next_batch,
		full_state,
		state_after,
		filter,
		..
	}: Params<'_>,
	ref room_id: OwnedRoomId,
) -> Result<(JoinedRoom, HashSet<OwnedUserId>, HashSet<OwnedUserId>)> {
	let initial = since == 0;
	let window =
		load_join_timeline(services, requester, room_id, since, next_batch, filter).await?;

	let timeline_changed = window.last_count.into_unsigned() > since;

	debug_assert!(
		window.pdus.is_empty() || timeline_changed,
		"if timeline events, last_timeline_count must be in the since window."
	);

	let include_state = timeline_changed || full_state || initial;
	let RoomMetadata {
		since_shortstatehash,
		horizon_shortstatehash,
		current_shortstatehash,
		receipt_events,
		encrypted_room,
		joined_since_last_sync,
		sticky_pdus,
		now,
	} = gather_room_metadata(params, room_id, &window, include_state)
		.boxed() // size firewall
		.await?;

	let hidden = current_shortstatehash
		.filter(|_| !state_after.requested())
		.map_async(|current| hidden_state(services, current, &window.pdus, filter))
		.unwrap_or_default()
		.await;

	let UserMetadata {
		witness,
		last_notification_read,
		thread_last_reads,
		last_privateread_update,
	} = gather_user_metadata(
		params,
		room_id,
		&window,
		&sticky_pdus,
		&receipt_events,
		encrypted_room,
	)
	.boxed() // size firewall
	.await;

	let (
		state_after,
		StateChanges {
			heroes,
			joined_member_count,
			invited_member_count,
			mut state_events,
			lazy_members,
		},
	) = current_shortstatehash
		.map(|current_shortstatehash| StateChangeParams {
			full_state: full_state || initial,
			state_after,
			since_shortstatehash,
			horizon_shortstatehash,
			after_shortstatehash: Some(current_shortstatehash),
			current_shortstatehash,
			joined_since_last_sync,
			hidden: &hidden,
			witness: witness.as_ref(),
			include_heroes: true,
		})
		.try_map_async(|changes| {
			compute_join_state_changes(services, requester.user_id, room_id, changes)
		})
		.map_ok(|changes| changes.unwrap_or_else(|| (state_after, StateChanges::default())))
		.await?;

	let quiet_round = window.pdus.is_empty();

	let joined_sender_member = take_sender_membership_for_join(
		&mut state_events,
		requester.user_id,
		state_after,
		joined_since_last_sync,
		quiet_round && window.resume.is_none(),
		initial,
	);

	let prev_batch =
		compute_join_prev_batch(&window, joined_sender_member.as_ref(), since, next_batch);

	let hidden_join = hidden_join(joined_sender_member.as_ref(), state_after, filter);

	let in_window = in_window(since, next_batch);

	let NotificationGates {
		send_notification_counts,
		send_notification_count_filter,
	} = compute_notification_gates(
		GateInputs {
			last_notification_read,
			thread_last_reads: &thread_last_reads,
			quiet_round,
			since,
		},
		in_window,
	);

	// `encrypted_room` is `Some` whenever timeline or state events are emitted.
	let encrypted = encrypted_room.unwrap_or(false);

	let aggregates = await_join_aggregates(LoadAggregates {
		services,
		requester,
		room_id,
		state_events: &state_events,
		timeline_pdus: window.pdus,
		joined_sender_member,
		encrypted,
		initial,
		joined_since_last_sync,
		since,
		next_batch,
		last_privateread_update,
		send_notification_counts,
		filter,
	})
	.await;

	// The device lists above still needed a replaced membership.
	let state_events = without_keys_of(&hidden, state_events)
		.into_iter()
		.chain(without_keys_of(&hidden, lazy_members))
		.chain(hidden)
		.chain(hidden_join);

	let flags = FinalizeJoinFlags {
		encrypted,
		full_state,
		state_after,
		limited: window.limited,
		joined_since_last_sync,
		initial,
		now,
	};

	let finalize = FinalizeJoinedRoom {
		services,
		requester,
		room_id,
		filter,
		state_events,
		aggregates,
		sticky_pdus,
		receipt_events,
		heroes,
		joined_member_count,
		invited_member_count,
		thread_last_reads: quiet_round.then_some(&thread_last_reads),
		send_notification_count_filter,
		flags,
		in_window,
		prev_batch,
	};

	let (joined_room, device_list_updates, left_encrypted_users) =
		finalize_joined_room(finalize).await;

	Ok((joined_room, device_list_updates, left_encrypted_users))
}

/// Reads the state a legacy client would miss because its timeline filter hides
/// the change.
///
/// Legacy state ends where the timeline starts, so the client would get such a
/// change in neither. Each key is read from current state, since state
/// resolution can drop the hidden event itself. A key whose current event the
/// timeline shows, or the state filter rejects, keeps its earlier state.
#[tracing::instrument(level = "trace", skip_all)]
async fn hidden_state(
	services: &Services,
	current_shortstatehash: ShortStateHash,
	window: &[(PduCount, PduEvent)],
	filter: &FilterDefinition,
) -> Vec<PduEvent> {
	let events = || window.iter().map(ref_at!(1));
	let wants = |event: &PduEvent| filter.room.state.matches(event);
	let shows = |event: &PduEvent| filter.room.timeline.matches(event);
	let shown =
		|event_id: &EventId| events().any(|event| event.event_id() == event_id && shows(event));

	events()
		.filter_map(|event| {
			event
				.state_key()
				.map(|state_key| (event, state_key))
		})
		.filter(|&(event, _)| !shows(event) && wants(event))
		.map(|(event, state_key)| event.kind().with_state_key(state_key))
		.sorted_unstable()
		.dedup()
		.stream()
		.filter_map(async |(event_type, state_key)| {
			services
				.state_accessor
				.state_get(current_shortstatehash, &event_type, &state_key)
				.inspect_err(inspect_debug_log)
				.ok()
				.await
		})
		.ready_filter(|event| wants(event) && !shown(event.event_id()))
		.collect()
		.await
}

/// Drops the events whose key one of the hidden events replaces.
fn without_keys_of(hidden: &[PduEvent], mut events: Vec<PduEvent>) -> Vec<PduEvent> {
	events.retain(|event| {
		!hidden.iter().any(|hidden| {
			hidden.kind() == event.kind() && hidden.state_key() == event.state_key()
		})
	});

	events
}

async fn compute_join_state_changes(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	changes: StateChangeParams<'_>,
) -> Result<(StateAfter, StateChanges)> {
	let StateChangeParams {
		full_state,
		state_after,
		since_shortstatehash,
		horizon_shortstatehash,
		current_shortstatehash,
		joined_since_last_sync,
		..
	} = changes;

	let state_changes = calculate_state_changes(services, sender_user, room_id, changes).await;

	let incremental = !full_state && !joined_since_last_sync && since_shortstatehash.is_some();

	if !state_after.requested() || incremental {
		return state_changes.map(|state_changes| (state_after, state_changes));
	}

	match state_changes {
		| Ok(state_changes) => Ok((state_after, state_changes)),
		| Err(after_error) => {
			let after_boundary = current_shortstatehash;
			let legacy_boundary = horizon_shortstatehash.unwrap_or(current_shortstatehash);

			warn!(target: "tuwunel_api_client::sync::v3",
				%room_id,
				%after_boundary,
				?after_error,
				"Failed to load requested state-after boundary; retrying legacy state."
			);

			let legacy = StateChangeParams {
				state_after: StateAfter::Off,
				include_heroes: false,
				..changes
			};

			let warn_legacy = |legacy_error: &Error| {
				warn!(target: "tuwunel_api_client::sync::v3",
					%room_id,
					%after_boundary,
					%legacy_boundary,
					?after_error,
					?legacy_error,
					"Failed to load state-after and legacy state boundaries."
				);
			};

			calculate_state_changes(services, sender_user, room_id, legacy)
				.inspect_err(warn_legacy)
				.map_ok(|state_changes| (StateAfter::Off, state_changes))
				.await
		},
	}
}

fn compute_join_prev_batch(
	window: &TimelineWindow,
	joined_sender_member: Option<&PduEvent>,
	since: u64,
	next_batch: u64,
) -> Option<PduCount> {
	timeline_prev_batch(&window.pdus, PduCount::Normal(next_batch), window.resume).or_else(|| {
		joined_sender_member
			.is_some()
			.then_some(since)
			.map(Into::into)
	})
}

async fn load_join_timeline(
	services: &Services,
	requester: Requester<'_>,
	room_id: &RoomId,
	since: u64,
	next_batch: u64,
	filter: &FilterDefinition,
) -> Result<TimelineWindow> {
	let timeline_limit: usize = filter
		.room
		.timeline
		.limit
		.map(TryInto::try_into)
		.map_expect("UInt to usize")
		.unwrap_or(10)
		.min(100);

	let query = TimelineQuery {
		requester,
		room_id,
		since: PduCount::Normal(since),
		next_batch: Some(PduCount::Normal(next_batch)),
		limit: timeline_limit,
	};

	load_timeline(services, query).await
}

async fn await_join_aggregates(
	LoadAggregates {
		services,
		requester,
		room_id,
		state_events,
		timeline_pdus,
		joined_sender_member,
		encrypted,
		initial,
		joined_since_last_sync,
		since,
		next_batch,
		last_privateread_update,
		send_notification_counts,
		filter,
	}: LoadAggregates<'_>,
) -> JoinAggregates {
	let sender_user = requester.user_id;
	let (notification_count, highlight_count, thread_counts) =
		notification_count_futures(services, sender_user, room_id, send_notification_counts);

	let private_read_events = last_privateread_update.gt(&since).then_async(|| {
		services
			.read_receipt
			.private_read_get(room_id, sender_user)
			.unwrap_or_default()
	});

	let typing_events = gather_typing_events(services, room_id, sender_user, since);

	let device_list_updates = gather_device_list_updates(
		services,
		room_id,
		timeline_membership_changes(&timeline_pdus, initial),
		state_events,
		initial,
		since,
		next_batch,
	);

	let room_events = collect_room_events(
		services,
		requester,
		timeline_pdus,
		joined_sender_member,
		encrypted,
		filter,
	);

	let account_data_events =
		collect_room_account_data(services, sender_user, room_id, joined_since_last_sync, since);

	let (
		(room_events, account_data_events),
		(typing_events, private_read_events),
		(notification_count, highlight_count, thread_counts),
		(device_list_updates, left_encrypted_users),
	) = join4(
		join(room_events, account_data_events),
		join(typing_events, private_read_events),
		join3(notification_count, highlight_count, thread_counts),
		device_list_updates,
	)
	.boxed() // size firewall
	.await;

	JoinAggregates {
		room_events,
		account_data_events,
		typing_events,
		private_read_events,
		notification_count,
		highlight_count,
		thread_counts,
		device_list_updates,
		left_encrypted_users,
	}
}

async fn finalize_joined_room<S, F, W>(
	FinalizeJoinedRoom {
		services,
		requester,
		room_id,
		filter,
		state_events,
		aggregates,
		sticky_pdus,
		receipt_events,
		heroes,
		joined_member_count,
		invited_member_count,
		thread_last_reads,
		send_notification_count_filter,
		flags,
		in_window,
		prev_batch,
	}: FinalizeJoinedRoom<'_, S, F, W>,
) -> (JoinedRoom, HashSet<OwnedUserId>, HashSet<OwnedUserId>)
where
	S: Iterator<Item = PduEvent> + Send,
	F: Fn(&UInt) -> bool,
	W: Fn(u64) -> bool,
{
	let JoinAggregates {
		room_events,
		account_data_events,
		typing_events,
		private_read_events,
		notification_count,
		highlight_count,
		thread_counts,
		device_list_updates,
		left_encrypted_users,
	} = aggregates;

	let FinalizeJoinFlags {
		encrypted,
		state_after,
		limited,
		joined_since_last_sync,
		initial,
		now,
		..
	} = flags;

	let want_thread_unread = filter.room.timeline.unread_thread_notifications;
	let event_fields = filter.event_fields.as_deref();

	let sender_user = requester.user_id;
	let state_events =
		assemble_state_events(services, state_events, requester, &room_events, filter, flags);

	// MSC4354: the timeline's own copy of a sticky event stands for it.
	let in_timeline = |pdu: &PduEvent| {
		room_events
			.iter()
			.any(|event| event.event_id().eq(pdu.event_id()))
	};

	let sticky_events = sticky_pdus
		.into_iter()
		.filter(|(_, pdu)| !in_timeline(pdu))
		.stream()
		.wide_then(|(_, pdu)| with_membership(services, pdu, sender_user, encrypted))
		.map(|pdu| trim_event_fields(pdu.into_format_at(now), event_fields))
		.collect();

	let (state_events, sticky_events) = join(state_events, sticky_events).await;

	let unread_notifications = assemble_unread_notifications(
		notification_count,
		highlight_count,
		thread_counts.as_ref(),
		send_notification_count_filter,
		want_thread_unread,
	);

	let args = BuildJoinedRoom {
		receipt_events,
		typing_events,
		private_read_events,
		state_events,
		account_data_events,
		room_events,
		sticky_events,
		heroes,
		joined_member_count,
		invited_member_count,
		unread_notifications,
		state_after,
		limited,
		joined_since_last_sync,
		prev_batch,
	};

	let joined_room = build_joined_room(args, event_fields);

	// Initial and busy rounds (no last-reads) send every thread's zero.
	let send_thread_zero = move |root: &OwnedEventId| {
		initial
			|| thread_last_reads
				.is_none_or(|reads| reads.get(root).copied().is_some_and(&in_window))
	};

	let send_threads = want_thread_unread
		&& send_thread_counts(
			!joined_room.is_empty(),
			thread_counts.iter().flat_map(ThreadCounts::keys),
			&send_thread_zero,
		);

	let thread_counts = send_threads
		.then_async(async move || match thread_counts {
			| Some(thread_counts) => thread_counts,
			| None =>
				services
					.pusher
					.thread_notification_counts(sender_user, room_id)
					.await,
		})
		.await;

	let unread_thread_notifications =
		assemble_thread_notifications(thread_counts, send_thread_zero);

	let joined_room = JoinedRoom {
		unread_thread_notifications,
		..joined_room
	};

	(joined_room, device_list_updates, left_encrypted_users)
}

async fn assemble_state_events(
	services: &Services,
	state_events: impl Iterator<Item = PduEvent> + Send,
	requester: Requester<'_>,
	room_events: &[PduEvent],
	filter: &FilterDefinition,
	FinalizeJoinFlags { encrypted, full_state, state_after, .. }: FinalizeJoinFlags,
) -> Vec<Raw<AnySyncStateEvent>> {
	let is_in_timeline = |event: &PduEvent| {
		room_events
			.iter()
			.map(Event::event_id)
			.any(is_equal_to!(event.event_id()))
	};

	// MSC4222: when the client opts into `state_after`, state events that
	// took effect within the timeline appear in both the timeline and the
	// state section, so the in-timeline exclusion is bypassed.
	let include_in_state = |event: &PduEvent| {
		let filter = &filter.room.state;
		filter.matches(event) && (full_state || state_after.requested() || !is_in_timeline(event))
	};

	let event_fields = filter.event_fields.as_deref();

	state_events
		.filter(include_in_state)
		.stream()
		.wide_then(|pdu| with_membership(services, pdu, requester.user_id, encrypted))
		.map(|pdu| strip_state_unsigned(pdu, requester, is_in_timeline))
		.map(|pdu| trim_event_fields(pdu.into_format(), event_fields))
		.collect()
		.await
}

fn build_joined_room(args: BuildJoinedRoom, event_fields: Option<&[String]>) -> JoinedRoom {
	let BuildJoinedRoom {
		receipt_events,
		typing_events,
		private_read_events,
		state_events,
		account_data_events,
		room_events,
		sticky_events,
		heroes,
		joined_member_count,
		invited_member_count,
		unread_notifications,
		state_after,
		limited,
		joined_since_last_sync,
		prev_batch,
	} = args;

	let edus: Vec<Raw<AnySyncEphemeralRoomEvent>> = receipt_events
		.into_iter()
		.map(at!(1))
		.chain(typing_events)
		.chain(private_read_events.into_iter().flatten())
		.collect();

	let state = state_after.wrap(StateEvents { events: state_events });

	let heroes = heroes
		.into_iter()
		.flatten()
		.map(TryInto::try_into)
		.filter_map(Result::ok)
		.collect();

	JoinedRoom {
		account_data: RoomAccountData { events: account_data_events },
		ephemeral: Ephemeral { events: edus },
		state,
		summary: RoomSummary {
			joined_member_count: joined_member_count.map(ruma_from_u64),
			invited_member_count: invited_member_count.map(ruma_from_u64),
			heroes,
		},
		timeline: Timeline {
			limited: limited || joined_since_last_sync,
			prev_batch: prev_batch.as_ref().map(ToString::to_string),
			events: room_events
				.into_iter()
				.map(|pdu| trim_event_fields(pdu.into_format(), event_fields))
				.collect(),
		},
		unread_notifications,
		// The caller adds these once it knows the room is reported.
		unread_thread_notifications: BTreeMap::new(),
		sticky: Sticky { events: sticky_events },
	}
}

fn collect_room_events<'a>(
	services: &'a Services,
	requester: Requester<'a>,
	timeline_pdus: Vec<(PduCount, PduEvent)>,
	joined_sender_member: Option<PduEvent>,
	encrypted: bool,
	filter: &'a FilterDefinition,
) -> impl Future<Output = Vec<PduEvent>> + Send + 'a {
	let sender_user = requester.user_id;
	let include_in_timeline = |event: &PduEvent| filter.room.timeline.matches(event);
	timeline_pdus
		.into_iter()
		.stream()
		.wide_filter_map(|item| ignored_filter(services, item, sender_user))
		.map(at!(1))
		.chain(joined_sender_member.into_iter().stream())
		.ready_filter(include_in_timeline)
		.wide_then(move |pdu| with_membership(services, pdu, sender_user, encrypted))
		.wide_then(move |pdu| {
			services
				.pdu_metadata
				.bundle_aggregations(requester, pdu)
		})
		.collect::<Vec<_>>()
}

/// Collects the user's account data on a room that the client is due.
///
/// That is what changed after `since`. A room joined since then also gives what
/// the user had stored on it before, such as a tag set at the invite.
#[tracing::instrument(level = "trace", skip_all)]
async fn collect_room_account_data(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	joined_since_last_sync: bool,
	since: u64,
) -> Vec<Raw<AnyRoomAccountDataEvent>> {
	let account_data = &services.account_data;

	// An initial sync reads from the start in any case.
	let fresh_join = joined_since_last_sync && since != 0;

	fresh_join
		.then_async(|| {
			account_data
				.current_in_room(room_id, sender_user, since)
				.collect()
		})
		.unwrap_or_else_async(|| {
			account_data
				.changes_since(Some(room_id), sender_user, since, None)
				.ready_filter_map(|e| extract_variant!(e, AnyRawAccountDataEvent::Room))
				.ready_filter(|e| since != 0 || !is_empty_account_data_event(e))
				.collect()
		})
		.await
}

/// Gives the timeline the requester's own join when it joined since the last
/// sync and this incremental window is empty.
///
/// The legacy state section gives the join up, so a fresh join never shows an
/// empty limited timeline. Under MSC4222 the client builds room state from
/// `state_after` alone, so the join stays there and the timeline gets a copy.
fn take_sender_membership_for_join(
	state_events: &mut Vec<PduEvent>,
	sender_user: &UserId,
	state_after: StateAfter,
	joined_since_last_sync: bool,
	timeline_empty: bool,
	initial: bool,
) -> Option<PduEvent> {
	if !(joined_since_last_sync && timeline_empty && !initial) {
		return None;
	}

	let is_sender_membership = |event: &PduEvent| {
		*event.event_type() == StateEventType::RoomMember.into()
			&& event
				.state_key()
				.is_some_and(is_equal_to!(sender_user.as_str()))
	};

	state_events
		.iter()
		.position(is_sender_membership)
		.map(|pos| match state_after.requested() {
			| true => state_events[pos].clone(),
			| false => state_events.swap_remove(pos),
		})
}

/// Returns the join given to the timeline when its filter would drop it there.
///
/// Legacy state gets it back, or the client would never learn of its own join.
/// MSC4222's `state_after` has kept it.
fn hidden_join(
	join: Option<&PduEvent>,
	state_after: StateAfter,
	filter: &FilterDefinition,
) -> Option<PduEvent> {
	join.filter(|&join| !state_after.requested() && !filter.room.timeline.matches(join))
		.cloned()
}

async fn gather_typing_events(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
	since: u64,
) -> Vec<Raw<AnySyncEphemeralRoomEvent>> {
	services
		.typing
		.last_typing_update(room_id)
		.and_then(async |count| {
			if count <= since {
				return Ok(Vec::<Raw<AnySyncEphemeralRoomEvent>>::new());
			}

			let typings = typings_event_for_user(services, room_id, sender_user).await?;

			Ok(vec![serde_json::from_str(&serde_json::to_string(&typings)?)?])
		})
		.unwrap_or(Vec::new())
		.await
}

fn timeline_membership_changes(
	timeline_pdus: &[(PduCount, PduEvent)],
	initial: bool,
) -> Vec<(MembershipState, OwnedUserId)> {
	timeline_pdus
		.iter()
		.filter(|_| !initial)
		.map(ref_at!(1))
		.filter_map(extract_membership)
		.collect::<Vec<_>>()
}

fn extract_membership(event: &PduEvent) -> Option<(MembershipState, OwnedUserId)> {
	let content: RoomMemberEventContent = event.get_content().ok()?;
	let user_id: OwnedUserId = event.state_key()?.parse().ok()?;

	Some((content.membership, user_id))
}

async fn gather_device_list_updates(
	services: &Services,
	room_id: &RoomId,
	timeline_membership_changes: Vec<(MembershipState, OwnedUserId)>,
	state_events: &[PduEvent],
	initial: bool,
	since: u64,
	next_batch: u64,
) -> (HashSet<OwnedUserId>, HashSet<OwnedUserId>) {
	let keys_changed = services
		.users
		.room_keys_changed(room_id, since, Some(next_batch))
		.map(|(user_id, _)| user_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let lists = (keys_changed, HashSet::new());

	state_events
		.iter()
		.filter(|_| !initial)
		.filter(|state_event| *state_event.event_type() == RoomMember)
		.filter_map(extract_membership)
		.chain(timeline_membership_changes)
		.fold(lists, |(mut dlu, mut leu): pair_of!(HashSet<_>), (membership, user_id)| {
			use MembershipState::*;

			match membership {
				| Join => dlu.insert(user_id),
				| Leave => leu.insert(user_id),
				| _ => false,
			};

			(dlu, leu)
		})
}
