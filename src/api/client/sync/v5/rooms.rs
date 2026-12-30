mod bump_stamp;
mod collected;
mod heroes;

#[cfg(test)]
mod tests;

use std::{
	borrow::Cow,
	collections::{BTreeMap, BTreeSet, HashSet},
};

use futures::{
	FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt,
	future::{join, join3, join4},
};
use ruma::{
	JsOption, MxcUri, OwnedEventId, OwnedMxcUri, RoomId, UInt, UserId,
	api::{
		Direction,
		client::sync::sync_events::{
			UnreadNotificationsCount,
			v5::{
				DisplayName,
				response::{Heroes, Room as ResponseRoom},
			},
		},
	},
	events::{
		AnyStrippedStateEvent, AnySyncStateEvent, AnySyncTimelineEvent, StateEventType,
		TimelineEventType, room::member::MembershipState,
	},
	serde::Raw,
};
use serde::Deserialize;
use tuwunel_core::{
	Error, Result, at, format_small_string, is_equal_to, ref_at,
	smallstr::SmallString,
	smallvec::SmallVec,
	utils::{
		BoolExt, IterStream, OptionExt, ReadyExt, TryFutureExtExt,
		hash::sha256::{
			Digest as Sha256Digest, delimited as sha256_delimited, hash as sha256_hash,
		},
		math::usize_from_ruma_bounded,
		result::{FlatOk, NotFound},
		stream::{BroadbandExt, WidebandExt},
		time::now_millis,
	},
	warn,
};
use tuwunel_matrix::{
	Event, StateKey,
	pdu::{PduCount, PduEvent, RawPduId},
};
use tuwunel_service::{
	Services,
	rooms::{pdu_metadata::Section, short::ShortStateHash, state_accessor::Resolved},
	sync::{RequiredState, Room, RoomConfig, UnreadState},
};

use self::{
	bump_stamp::{knock_bump_stamp, room_bump_stamp},
	collected::{Collected, Outcome, Unread},
	heroes::calculate_heroes,
};
use super::{
	super::{
		TimelineQuery, load_sticky_events, load_timeline_fallible, own_departure, stand_in_leave,
		strip_state_unsigned,
	},
	Connection, ListIds, SyncInfo, WindowRoom, departed, joined_since, stripped_content,
	stripped_state,
};
use crate::{ignored_filter, utils::bundled_in, with_membership};

#[derive(Debug)]
pub(super) enum Failure {
	Timeline(Error),
	Payload(Error),
}

#[derive(Deserialize)]
struct NameContent<'a> {
	#[serde(borrow)]
	name: Cow<'a, str>,
}

#[derive(Deserialize)]
struct AvatarContent {
	url: Option<OwnedMxcUri>,
}

type ThreadCounts = BTreeMap<OwnedEventId, (u64, u64)>;
type EventTypeString = SmallString<[u8; 32]>;
type TimelineMembers<'a> = SmallVec<[&'a str; 2]>;
pub(super) type RoomDetails = (usize, HashSet<(StateEventType, StateKey)>);
pub(super) type Delivery = (ResponseRoom, StateRead, StickyEvents);
pub(super) type StickyEvents = Vec<Raw<AnySyncTimelineEvent>>;
pub(super) type StateRead = (Option<ShortStateHash>, UnreadState);
type StateEvent = Raw<AnySyncStateEvent>;
type TimelineEvents = [(PduCount, Raw<AnySyncTimelineEvent>)];
type StrippedEvent = Raw<AnyStrippedStateEvent>;
type Selected = ((StateEventType, StateKey), Option<OwnedEventId>, bool);
type CollectedState = (Vec<StateEvent>, StateRead);
type Snapshots = (Option<ShortStateHash>, Option<(PduCount, ShortStateHash)>);

/// Most timeline events one room returns per response, as legacy sync allows.
const TIMELINE_LIMIT_MAX: usize = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StateMode {
	Full,
	Delta(PduCount),
}

#[derive(Clone, Copy)]
struct StateSelection<'a> {
	mode: StateMode,
	previous: Option<&'a [u64]>,
	changed: bool,
	delivered: ShortStateHash,
	unread: &'a [u64],
}

pub(super) struct RoomParams<'a> {
	pub(super) sync_info: SyncInfo<'a>,
	pub(super) conn: &'a Connection,
	pub(super) window_room: &'a WindowRoom,
	pub(super) room: &'a Room,

	/// Whether the client's settings for the room changed since its last delivery.
	pub(super) config_changed: bool,

	pub(super) room_details: RoomDetails,

	/// Whether the sticky events extension selects the room (MSC4480).
	pub(super) owes_sticky: bool,
}

struct RequiredStateParams<'a> {
	sync_info: SyncInfo<'a>,
	room_id: &'a RoomId,
	selection: StateSelection<'a>,
	required_state: &'a HashSet<(StateEventType, StateKey)>,
	timeline_pdus: &'a [(PduCount, PduEvent)],
	sticky_pdus: &'a [(PduCount, PduEvent)],
	encrypted: bool,
}

/// What decides whether a delta sends one requested state event.
///
/// The event is sent when it is newer than the delta's base, when the room held
/// a different event at the base, when the last delivery could not read it, or
/// when it is a lazily loaded member.
#[derive(Clone, Copy, Debug, Default)]
struct Candidate {
	/// The event's timeline position, absent for an outlier.
	count: Option<PduCount>,

	/// Whether it was selected as a lazily loaded member.
	lazy: bool,

	/// Whether the last delivery found its event due but could not read it.
	left_unread: bool,

	/// Whether the room held the same event at the delta's base.
	same_at_since: bool,
}

#[tracing::instrument(
	name = "room",
	level = "debug",
	skip_all,
	fields(room_id, roomsince)
)]
pub(super) async fn handle_room(
	RoomParams {
		sync_info,
		conn,
		window_room,
		room,
		config_changed,
		room_details,
		owes_sticky,
	}: RoomParams<'_>,
) -> Result<Delivery, Failure> {
	let SyncInfo {
		services,
		sender_user,
		previous_connection_pos,
		direct_rooms,
		..
	} = sync_info;

	let requester = sync_info.requester();
	let WindowRoom { lists, membership, room_id, .. } = window_room;
	let roomsince = room.roomsince;

	if departed(membership.as_ref()) {
		return leave_or_ban_response(sync_info, conn, window_room, roomsince)
			.map_ok(|payload| (payload, (None, room.unread_state.clone()), Vec::new()))
			.map_err(Failure::Payload)
			.await;
	}

	let pending = matches!(membership, Some(MembershipState::Invite | MembershipState::Knock));

	let encrypted = services.state_accessor.is_encrypted_room(room_id);

	let (timeline_limit, required_state) = room_details;
	let allowed = membership_allows_required_state(membership.as_ref());

	let timeline = allowed.then_async(|| {
		load_timeline_fallible(services, TimelineQuery {
			requester,
			room_id,
			since: PduCount::Normal(roomsince),
			next_batch: Some(PduCount::from(conn.next_batch)),
			limit: timeline_limit,
		})
	});

	let timeline = timeline
		.map(Option::transpose)
		.map_err(Failure::Timeline);

	// MSC4480: one instant decides both which events are sticky and their TTL.
	let now = now_millis();
	let sticky_pdus = owes_sticky
		.then_async(|| sticky_candidates(sync_info, conn, room_id, roomsince, now))
		.map(Option::unwrap_or_default);

	let (encrypted, timeline, sticky_pdus) = join3(encrypted, timeline, sticky_pdus).await;

	// A failed load must fail the room, else roomsince advances past unsent events.
	let window = timeline?.unwrap_or_default();

	let limited = room_timeline_limited(timeline_limit, window.limited);

	let prev_batch = window
		.pdus
		.first()
		.map(at!(0))
		.or(window.resume)
		.map(|count| count.token_past(Direction::Backward))
		.map(|count| count.into_unsigned().to_string());

	let bump_stamp = match membership {
		| Some(MembershipState::Knock) => {
			// Redelivered rooms retain their own membership baseline even before roomsince.
			knock_bump_stamp(window_room.event_count, conn.next_batch)
		},
		| _ =>
			room_bump_stamp(
				services,
				requester,
				room_id,
				PduCount::Normal(roomsince),
				PduCount::from(conn.next_batch),
				window.last_count,
			)
			.map_err(Failure::Timeline)
			.await?,
	};

	let mode = state_mode(roomsince, room.required_state.is_empty());
	let state = StateSelection {
		mode,
		previous: config_changed.then_some(room.required_state.as_slice()),
		changed: allowed && state_may_have_changed(mode, window.last_count),
		delivered: room.shortstatehash,
		unread: &room.unread_state,
	};

	// MSC4480: a sticky event alone brings no more than its sender's membership.
	let required_state = allowed
		.and_is(state.changed || state.previous.is_some() || !sticky_pdus.is_empty())
		.then_some(required_state)
		.unwrap_or_default();

	let required_state = collect_required_state(RequiredStateParams {
		sync_info,
		room_id,
		selection: state,
		required_state: &required_state,
		timeline_pdus: &window.pdus,
		sticky_pdus: &sticky_pdus,
		encrypted,
	});

	// TODO: figure out a timestamp we can use for remote invites
	let stripped_state = stripped_state(services, sender_user, room_id, membership.as_ref());

	let section = Section::reported(limited);
	let timeline = window
		.pdus
		.iter()
		.stream()
		.filter_map(|item| ignored_filter(services, item.clone(), sender_user))
		.wide_then(|(position, pdu)| {
			with_membership(services, pdu, sender_user, encrypted).map(move |pdu| (position, pdu))
		})
		.wide_then(|item| bundled_in(services, requester, section, item))
		.map(|(position, pdu)| (position, Event::into_format(pdu)))
		.collect::<Vec<_>>();

	let meta = room_meta_future(services, room_id);
	let events = join3(timeline, required_state, stripped_state);
	let member_counts = member_counts_future(services, room_id);
	let notification_counts = notification_counts_future(services, sender_user, room_id);
	let (
		(room_name, room_avatar),
		(timeline, (required_state, state_read), stripped_state),
		(joined_count, invited_count),
		(highlight_count, notification_count, _last_notification_read, thread_counts),
	) = join4(meta, events, member_counts, notification_counts)
		.boxed() // size firewall
		.await;

	let (room_name, room_avatar) =
		knock_meta(membership.as_ref(), stripped_state.as_deref(), room_name, room_avatar);

	let (heroes, heroes_name, heroes_avatar) = resolve_heroes(
		services,
		sender_user,
		room_id,
		room_name.as_ref(),
		room_avatar.as_deref(),
	)
	.await;

	let previous_connection_pos = previous_connection_pos.filter(|_| !pending);
	let (initial, num_live) =
		room_timeline_metadata(roomsince, previous_connection_pos, &timeline);

	let sticky = sticky_events(sync_info, sticky_pdus, &timeline, encrypted, now).await;
	let timeline = timeline.into_iter().map(at!(1)).collect();
	let unread_notifications =
		merge_unread_notifications(highlight_count, notification_count, &thread_counts);

	let payload = ResponseRoom {
		initial,
		lists: lists.clone(),
		membership: membership.clone(),
		name: room_name.or(heroes_name),
		avatar: JsOption::from_option(room_avatar.or(heroes_avatar)),
		is_dm: direct_rooms.contains(room_id).then_some(true),
		heroes,
		required_state,
		invite_state: stripped_state,
		prev_batch: prev_batch.as_deref().map(Into::into),
		num_live,
		limited,
		timeline,
		bump_stamp,
		joined_count,
		invited_count,
		unread_notifications,
		unstable_expanded_timeline: false,
	};

	Ok((payload, state_read, sticky))
}

/// MSC4480: whether the room gained a sticky event as older history since
/// `roomsince`.
///
/// Such an event advances none of the counts a room's payload goes by, and the
/// cursor passes it once this response is complete.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn gained_older_sticky(
	SyncInfo { services, .. }: SyncInfo<'_>,
	conn: &Connection,
	room_id: &RoomId,
	roomsince: u64,
) -> bool {
	services
		.sticky
		.has_backfilled(room_id, roomsince, conn.next_batch, now_millis())
		.await
}

/// MSC4480: the unexpired sticky events to send for a selected room, before its
/// timeline is known.
///
/// A join since `roomsince` owes every unexpired one, as a room new to the
/// connection is owed.
#[tracing::instrument(level = "trace", skip_all)]
async fn sticky_candidates(
	sync_info @ SyncInfo { services, sender_user, .. }: SyncInfo<'_>,
	conn: &Connection,
	room_id: &RoomId,
	roomsince: u64,
	now: u64,
) -> Vec<(PduCount, PduEvent)> {
	let joined = roomsince > 0 && joined_since(services, room_id, sender_user, roomsince).await;
	let since = if joined { 0 } else { roomsince };
	let requester = sync_info.requester();

	load_sticky_events(services, requester, room_id, since, conn.next_batch, now).await
}

/// MSC4480: formats the sticky events this response's timeline does not carry.
///
/// The timeline's own copy stands for an event in both.
#[tracing::instrument(level = "trace", skip_all)]
async fn sticky_events(
	SyncInfo { services, sender_user, .. }: SyncInfo<'_>,
	sticky_pdus: Vec<(PduCount, PduEvent)>,
	timeline: &TimelineEvents,
	encrypted: bool,
	now: u64,
) -> StickyEvents {
	let in_timeline = |count: &PduCount| {
		timeline
			.iter()
			.map(at!(0))
			.any(is_equal_to!(*count))
	};

	sticky_pdus
		.into_iter()
		.filter(|(count, _)| !in_timeline(count))
		.stream()
		.wide_then(|(_, pdu)| with_membership(services, pdu, sender_user, encrypted))
		.map(|pdu| pdu.into_format_at(now))
		.collect()
		.await
}

async fn leave_or_ban_response(
	sync_info @ SyncInfo { services, sender_user, .. }: SyncInfo<'_>,
	conn: &Connection,
	WindowRoom { lists, membership, room_id, .. }: &WindowRoom,
	roomsince: u64,
) -> Result<ResponseRoom> {
	let requester = sync_info.requester();

	// Clients read the departure from this event, not `membership`.
	let member_event = match membership {
		| Some(MembershipState::Ban) => services
			.state_accessor
			.room_state_get(room_id, &StateEventType::RoomMember, sender_user.as_str())
			.await
			.optional()
			.inspect_err(|error| warn!(%room_id, %sender_user, %error, "Unreadable member event"))
			.ok()
			.flatten()
			.map(|event| event.served_unfolded_to(Some(requester))),
		| _ => own_departure(services, room_id, requester).await,
	};

	let member_event = member_event.map(Event::into_format).or_else(|| {
		matches!(membership, Some(MembershipState::Leave))
			.then(|| stand_in_leave(services, room_id, sender_user))
			.and_then(Result::ok)
	});

	Ok(ResponseRoom {
		initial: roomsince.eq(&0).then_some(true),
		lists: lists.clone(),
		membership: membership.clone(),
		prev_batch: Some(conn.next_batch.to_string().into()),
		limited: true,
		required_state: member_event.into_iter().collect(),
		..Default::default()
	})
}

pub(super) fn merged_room_details(
	conn: &Connection,
	lists: &ListIds,
	room_id: &RoomId,
) -> RoomDetails {
	lists
		.iter()
		.filter_map(|list_id| conn.lists.get(list_id))
		.map(|list| &list.room_details)
		.chain(conn.subscriptions.get(room_id))
		.fold((0_usize, HashSet::new()), |mut details, config| {
			details.0 = details.0.max(usize_from_ruma_bounded(
				config.timeline_limit,
				TIMELINE_LIMIT_MAX,
				TIMELINE_LIMIT_MAX,
			));

			details
				.1
				.extend(config.required_state.iter().cloned());

			details
		})
}

pub(super) fn room_config((timeline_limit, required_state): &RoomDetails) -> RoomConfig {
	let timeline_limit = u64::try_from(*timeline_limit).expect("timeline limit must fit u64");
	let digest = sha256_hash(timeline_limit.to_be_bytes());

	required_state.iter().fold(
		(digest_word(digest), RequiredState::new()),
		|(hash, mut selectors), (event_type, state_key)| {
			let entry = required_state_hash(event_type, state_key.as_str());

			selectors.extend(state_key.as_str().ne("$LAZY").then_some(entry));

			(hash ^ entry, selectors)
		},
	)
}

fn state_mode(roomsince: u64, unknown: bool) -> StateMode {
	match (roomsince, unknown) {
		| (0, _) | (_, true) => StateMode::Full,
		| (roomsince, false) => StateMode::Delta(PduCount::Normal(roomsince)),
	}
}

fn required_state_hash(event_type: &StateEventType, state_key: &str) -> u64 {
	let event_type: EventTypeString = format_small_string!("{event_type}");
	let digest = sha256_delimited([event_type.as_str(), state_key].into_iter());

	digest_word(digest)
}

fn digest_word(digest: Sha256Digest) -> u64 {
	u64::from_be_bytes(
		digest[..8]
			.try_into()
			.expect("SHA-256 digest must contain eight bytes"),
	)
}

pub(super) fn membership_allows_required_state(membership: Option<&MembershipState>) -> bool {
	matches!(membership, None | Some(MembershipState::Join))
}

/// Whether a room's newest event lies past the delta cursor.
///
/// State changes arrive as timeline events, so a room with nothing newer than
/// the cursor has none to report. A full sync always reports.
fn state_may_have_changed(state_mode: StateMode, last_timeline_count: PduCount) -> bool {
	match state_mode {
		| StateMode::Full => true,
		| StateMode::Delta(since) => last_timeline_count > since,
	}
}

fn room_timeline_limited(timeline_limit: usize, limited: bool) -> bool {
	timeline_limit > 0 && limited
}

fn room_timeline_metadata<Event>(
	roomsince: u64,
	previous_connection_pos: Option<u64>,
	timeline_pdus: &[(PduCount, Event)],
) -> (Option<bool>, Option<UInt>) {
	let initial = roomsince.eq(&0).then_some(true);
	let num_live = previous_connection_pos
		.map(PduCount::from)
		.and_then(|previous_connection_pos| {
			timeline_pdus
				.iter()
				.rev()
				.map(|(position, _)| *position)
				.take_while(|position| *position > previous_connection_pos)
				.count()
				.try_into()
				.ok()
		});

	(initial, num_live)
}

/// The name and avatar a knocked room's summary gives where room state has none.
///
/// A remote knock leaves this server no room state, so its summary names the
/// room.
fn knock_meta(
	membership: Option<&MembershipState>,
	stripped_state: Option<&[StrippedEvent]>,
	room_name: Option<DisplayName>,
	room_avatar: Option<OwnedMxcUri>,
) -> (Option<DisplayName>, Option<OwnedMxcUri>) {
	let summary = stripped_state
		.filter(|_| membership == Some(&MembershipState::Knock))
		.unwrap_or_default();

	let room_name = room_name.or_else(|| {
		stripped_content(summary, &StateEventType::RoomName)
			.filter(|content: &NameContent<'_>| !content.name.is_empty())
			.map(|content| DisplayName::from(&*content.name))
	});

	let room_avatar = room_avatar.or_else(|| {
		stripped_content(summary, &StateEventType::RoomAvatar)
			.and_then(|content: AvatarContent| content.url)
	});

	(room_name, room_avatar)
}

async fn resolve_heroes(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	room_name: Option<&DisplayName>,
	room_avatar: Option<&MxcUri>,
) -> (Option<Heroes>, Option<DisplayName>, Option<OwnedMxcUri>) {
	services
		.config
		.client
		.sync
		.calculate_heroes
		.then_async(|| calculate_heroes(services, sender_user, room_id, room_name, room_avatar))
		.await
		.unwrap_or_default()
}

fn room_meta_future<'a>(
	services: &'a Services,
	room_id: &'a RoomId,
) -> impl Future<Output = (Option<DisplayName>, Option<OwnedMxcUri>)> + Send + 'a {
	let room_name = services
		.state_accessor
		.get_name(room_id)
		.map_ok(Into::into)
		.map(Result::ok);

	let room_avatar = services
		.state_accessor
		.get_avatar(room_id)
		.map_ok(|content| content.url)
		.ok()
		.map(Option::flatten);

	join(room_name, room_avatar)
}

fn member_counts_future<'a>(
	services: &'a Services,
	room_id: &'a RoomId,
) -> impl Future<Output = (Option<UInt>, Option<UInt>)> + Send + 'a {
	let joined_count = services
		.state_cache
		.room_joined_count(room_id)
		.map_ok(TryInto::try_into)
		.map_ok(Result::ok)
		.map(FlatOk::flat_ok);

	let invited_count = services
		.state_cache
		.room_invited_count(room_id)
		.map_ok(TryInto::try_into)
		.map_ok(Result::ok)
		.map(FlatOk::flat_ok);

	join(joined_count, invited_count)
}

fn notification_counts_future<'a>(
	services: &'a Services,
	sender_user: &'a UserId,
	room_id: &'a RoomId,
) -> impl Future<Output = (Option<UInt>, Option<UInt>, Result<u64>, ThreadCounts)> + Send + 'a {
	let highlight_count = services
		.pusher
		.highlight_count(sender_user, room_id)
		.map(TryInto::try_into)
		.map(Result::ok);

	let notification_count = services
		.pusher
		.notification_count(sender_user, room_id)
		.map(TryInto::try_into)
		.map(Result::ok);

	let last_read_count = services
		.pusher
		.last_notification_read(sender_user, room_id);

	let thread_counts = services
		.pusher
		.thread_notification_counts(sender_user, room_id);

	join4(highlight_count, notification_count, last_read_count, thread_counts)
}

// MSC3771/MSC3773: SSS v5 has no per-thread bucket; fold into the room total.
fn merge_unread_notifications(
	highlight_count: Option<UInt>,
	notification_count: Option<UInt>,
	thread_counts: &ThreadCounts,
) -> UnreadNotificationsCount {
	let (thread_notifications, thread_highlights) = thread_counts
		.values()
		.fold((0_u64, 0_u64), |(n, h), &(notifs, hl)| {
			(n.saturating_add(notifs), h.saturating_add(hl))
		});

	let merge = |total: u64| {
		move |count: UInt| count.saturating_add(UInt::try_from(total).unwrap_or_default())
	};

	UnreadNotificationsCount {
		highlight_count: highlight_count.map(merge(thread_highlights)),
		notification_count: notification_count.map(merge(thread_notifications)),
	}
}

async fn collect_required_state(
	RequiredStateParams {
		sync_info: sync_info @ SyncInfo { services, sender_user, .. },
		room_id,
		selection,
		required_state,
		timeline_pdus,
		sticky_pdus,
		encrypted,
	}: RequiredStateParams<'_>,
) -> CollectedState {
	let requester = sync_info.requester();

	let StateSelection {
		mode: state_mode,
		previous,
		changed,
		delivered,
		unread: unread_keys,
	} = selection;

	let previous = previous.map(fingerprint_index);
	let unread = fingerprint_index(unread_keys);

	let lazy = required_state
		.iter()
		.any(is_equal_to!(&(StateEventType::RoomMember, "$LAZY".into())));

	let compared = changed
		&& required_state
			.iter()
			.any(|(_, state_key)| state_key != "$LAZY");

	let (current, since_state) = state_snapshots(services, room_id, selection, compared).await;

	// Equal hashes exclude changes, but newly requested keys may still be due.
	let state_unchanged = !changed
		|| since_state
			.is_some_and(|(_, since_shortstatehash)| current == Some(since_shortstatehash));

	// Keys skipped as unchanged vouch for no snapshot, so the room keeps its last one.
	let snapshot = current.filter(|_| !state_unchanged);

	let since_state = resolve_since(services, since_state.filter(|_| !state_unchanged)).await;

	// MSC4480: the senders of sticky events are lazy-loaded as well.
	let timeline_senders = timeline_pdus
		.iter()
		.chain(sticky_pdus)
		.filter(|_| lazy)
		.map(ref_at!(1))
		.map(Event::sender)
		.map(UserId::as_str);

	let timeline_member_targets = timeline_pdus
		.iter()
		.filter(|_| lazy)
		.map(ref_at!(1))
		.filter(|event| *event.event_type() == TimelineEventType::RoomMember)
		.filter_map(Event::state_key);

	let mut timeline_members: TimelineMembers<'_> = timeline_senders
		.chain(timeline_member_targets)
		.collect();

	timeline_members.sort_unstable();
	timeline_members.dedup();

	let lazy_members = timeline_members
		.iter()
		.map(|&member| (StateEventType::RoomMember, StateKey::from_str(member)));

	let is_lazy_member = |event_type: &StateEventType, state_key: &str| {
		*event_type == StateEventType::RoomMember
			&& timeline_members.binary_search(&state_key).is_ok()
	};

	let in_timeline = |event: &PduEvent| {
		timeline_pdus
			.iter()
			.map(ref_at!(1))
			.map(Event::event_id)
			.any(is_equal_to!(event.event_id()))
	};

	let evaluated = !state_unchanged || previous.is_some();

	required_state
		.iter()
		.filter(|_| evaluated)
		.cloned()
		.map(|state| Ok((state, None, false)))
		.stream()
		.chain(wildcard_state(services, room_id, required_state, evaluated))
		.chain(
			lazy_members
				.map(|state| Ok((state, None, true)))
				.stream(),
		)
		.broad_then(async |selected| -> Outcome {
			let ((event_type, state_key), event_id, lazy) = selected?;
			let state_key: StateKey = match state_key.as_str() {
				| "$LAZY" | "*" => return Ok(None),
				| "$ME" => sender_user.as_str().into(),
				| _ => state_key,
			};

			// A member of the timeline is always sent once, by its lazy candidate.
			if !lazy && is_lazy_member(&event_type, &state_key) {
				return Ok(None);
			}

			let state_mode = previous
				.as_ref()
				.filter(|previous| {
					!fingerprints_cover(previous, &event_type, state_key.as_str(), sender_user)
				})
				.map(|_| StateMode::Full)
				.unwrap_or(state_mode);

			if state_unchanged && !lazy && state_mode != StateMode::Full {
				return Ok(None);
			}

			// A key that cannot be resolved is not yet known to be due, so it records zero.
			let event_id = match event_id {
				| Some(event_id) => Some(event_id),
				| None =>
					current_state_id(services, room_id, &event_type, &state_key)
						.map_err(|_| Unread::Unresolved)
						.await?,
			};

			let Some(event_id) = event_id else {
				return Ok(None);
			};

			let pdu_id = services.timeline.get_pdu_id(&event_id).await.ok();
			let count = pdu_id.map(RawPduId::pdu_count);
			let left_unread =
				fingerprints_cover(&unread, &event_type, state_key.as_str(), sender_user);

			let comparable = !lazy && !left_unread && state_mode != StateMode::Full;

			// Only a delivered snapshot vouches for an outlier; the cursor's snapshot
			// may already hold one the client was never sent.
			let same_at_since = since_state
				.as_ref()
				.filter(|(since, _)| {
					comparable && count.map_or(delivered != 0, |count| count <= *since)
				})
				.map_async(|(_, base)| {
					services
						.state_accessor
						.state_get_id(base, &event_type, &state_key)
						.ok()
				})
				.await
				.flatten()
				.is_some_and(|previous_event_id| previous_event_id == event_id);

			let candidate = Candidate { count, lazy, left_unread, same_at_since };

			if !state_is_required(state_mode, candidate) {
				return Ok(None);
			}

			let pdu = match pdu_id {
				| None => services.timeline.get_outlier_pdu(&event_id).await,
				| Some(pdu_id) =>
					services
						.timeline
						.get_pdu_from_id(&pdu_id)
						.or_else(|_| services.timeline.get_outlier_pdu(&event_id))
						.await,
			};

			// A due event that cannot be read leaves its key for the next delivery to send.
			let unread_key =
				|_: Error| Unread::Unreadable(required_state_hash(&event_type, &state_key));

			let pdu = pdu
				.inspect_err(|error| {
					warn!(%room_id, %event_id, %error, "Unreadable required state event");
				})
				.map_err(unread_key)?;

			let pdu = with_membership(services, pdu, sender_user, encrypted).await;
			let pdu = strip_state_unsigned(pdu, requester, in_timeline);

			let settled = left_unread.then(|| required_state_hash(&event_type, &state_key));

			Ok(Some((Event::into_format(pdu), settled)))
		})
		.ready_fold_default(Collected::push)
		.map(|collected| collected.finish(snapshot, unread_keys))
		.await
}

fn fingerprint_index(keys: &[u64]) -> BTreeSet<u64> { keys.iter().copied().collect() }

/// The room's current snapshot and the base a delta compares requested state with.
///
/// The current snapshot is read before any state key, so a change racing the
/// read is sent again rather than lost. The base is the snapshot the room's
/// required state was last delivered from, or without one, the snapshot before
/// the first event past the cursor.
async fn state_snapshots(
	services: &Services,
	room_id: &RoomId,
	StateSelection { mode, changed, delivered, .. }: StateSelection<'_>,
	compared: bool,
) -> Snapshots {
	let current = changed
		.then_async(|| {
			services
				.state
				.get_room_shortstatehash(room_id)
				.inspect_err(|error| warn!(%room_id, %error, "Unreadable room state snapshot"))
				.ok()
		})
		.await
		.flatten();

	// Falling back to current state would match every entry against itself.
	let since_state = match mode {
		| StateMode::Delta(since) if compared && delivered != 0 => Some((since, delivered)),
		| StateMode::Delta(since) if compared =>
			services
				.timeline
				.next_shortstatehash(room_id, since)
				.map_ok(|shortstatehash| (since, shortstatehash))
				.inspect_err(|error| warn!(%room_id, %error, "Unreadable state past the cursor"))
				.ok()
				.await,
		| _ => None,
	};

	(current, since_state)
}

/// Resolves the since state once for all the keys compared with it.
///
/// The caller passes none for an unchanged state, whose keys are not compared.
async fn resolve_since(
	services: &Services,
	since_state: Option<(PduCount, ShortStateHash)>,
) -> Option<(PduCount, Resolved)> {
	since_state
		.map_async(async |(since, shortstatehash)| {
			let base = services
				.state_accessor
				.resolve(shortstatehash)
				.await;

			(since, base)
		})
		.await
}

/// The current state listed under each wildcard selector a delivery evaluates.
///
/// A listing that cannot be read is logged and yielded as an unresolved key: it
/// may hide an event that was due, so the delivery records zero.
fn wildcard_state<'a>(
	services: &'a Services,
	room_id: &'a RoomId,
	required_state: &'a HashSet<(StateEventType, StateKey)>,
	evaluated: bool,
) -> impl Stream<Item = Result<Selected, Unread>> + Send + 'a {
	required_state
		.iter()
		.filter(move |(_, state_key)| evaluated && state_key == "*")
		.stream()
		.flat_map(move |(event_type, _)| {
			services
				.state_accessor
				.room_state_keys_with_ids(room_id, event_type)
				.inspect_err(move |error| {
					warn!(%room_id, %event_type, %error, "Unreadable required state keys");
				})
				.map_err(|_| Unread::Unresolved)
				.map_ok(move |(state_key, event_id)| {
					((event_type.clone(), state_key), Some(event_id), false)
				})
		})
}

/// Whether a set of key fingerprints covers one state key.
///
/// A fingerprint covers its own key, every key of its type when it is a wildcard,
/// and the syncing user's key when it is `$ME`.
fn fingerprints_cover(
	fingerprints: &BTreeSet<u64>,
	event_type: &StateEventType,
	state_key: &str,
	sender_user: &UserId,
) -> bool {
	let contains = |key| fingerprints.contains(&required_state_hash(event_type, key));

	!fingerprints.is_empty()
		&& (contains("*")
			|| contains(state_key)
			|| (state_key == sender_user.as_str() && contains("$ME")))
}

/// The ID of the event the room's current state holds under one requested key.
///
/// A key the state does not hold is absent; any other failure is logged and
/// returned, since the event it hides may still be due.
async fn current_state_id(
	services: &Services,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<OwnedEventId>> {
	services
		.state_accessor
		.room_state_get_id(room_id, event_type, state_key)
		.map(NotFound::present)
		.inspect_err(|error| {
			warn!(%room_id, %event_type, %state_key, %error, "Unreadable required state key");
		})
		.await
}

fn state_is_required(
	state_mode: StateMode,
	Candidate { count, lazy, left_unread, same_at_since }: Candidate,
) -> bool {
	lazy || left_unread
		|| match state_mode {
			| StateMode::Full => true,
			| StateMode::Delta(since) =>
				count.is_some_and(|count| count > since) || !same_at_since,
		}
}
