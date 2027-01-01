use std::collections::BTreeMap;

use futures::{
	FutureExt, StreamExt, TryFutureExt, TryStreamExt,
	future::{join, join3, join4, try_join},
};
use ruma::{
	OwnedEventId, OwnedUserId, RoomId, UserId,
	events::{
		AnySyncEphemeralRoomEvent, StateEventType,
		TimelineEventType::*,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	serde::Raw,
};
use tuwunel_core::{
	Result, at,
	error::inspect_debug_log,
	is_equal_to, is_false, ref_at,
	result::FlatOk,
	utils::{
		BoolExt, IterStream, ReadyExt, TryFutureExtExt,
		future::{OptionFutureExt, OptionStream},
		option::OptionExt,
		result::NotFound,
		stream::{BroadbandExt, TryBroadbandExt, TryReadyExt},
		time::now_millis,
	},
};
use tuwunel_matrix::{
	Event, TypeStateKey,
	event::Matches,
	pdu::{PduCount, PduEvent},
};
use tuwunel_service::{
	Services,
	rooms::{
		lazy_loading,
		lazy_loading::{Options, Witness},
		short::{ShortEventId, ShortStateHash},
		state_accessor::Base,
	},
};

use super::{
	super::{TimelineWindow, joined_since, load_sticky_events},
	Params, StateChangeParams, StateChanges,
	ephemeral::{gather_receipt_events, shows_receipts},
	joined::RoomMetadata,
	left::log_horizon_error,
	missing_room_state,
};

pub(super) struct UserMetadata {
	pub(super) witness: Option<Witness>,
	pub(super) last_notification_read: Option<u64>,
	pub(super) thread_last_reads: BTreeMap<OwnedEventId, u64>,
	pub(super) last_privateread_update: u64,
}

pub(super) async fn gather_room_metadata(
	params @ Params {
		services,
		requester,
		since,
		next_batch,
		full_state,
		..
	}: Params<'_>,
	room_id: &RoomId,
	window: &TimelineWindow,
	read_sticky: bool,
) -> Result<RoomMetadata> {
	// MSC4354: a sticky event brings its sender's membership along.
	let include_state = read_sticky || full_state;

	let since_shortstatehash = include_state.then_async(|| {
		services
			.timeline
			.prev_shortstatehash(room_id, PduCount::Normal(since).saturating_add(1))
			.ok()
	});

	let horizon_shortstatehash = window
		.pdus
		.first()
		.map(at!(0))
		.map_async(|count| {
			services
				.timeline
				.get_shortstatehash(room_id, count)
				.inspect_err(log_horizon_error)
		});

	let current_shortstatehash = include_state.then_async(|| {
		joined_shortstatehash(services, requester.user_id, room_id, window.last_count)
	});

	let encrypted_room =
		include_state.then_async(|| services.state_accessor.is_encrypted_room(room_id));

	// MSC4354: a fresh join is owed every unexpired sticky event.
	let now = now_millis();
	let timeline_changed = window.last_count.into_unsigned().gt(&since);
	let load_sticky =
		|since| load_sticky_events(services, requester, room_id, since, next_batch, now);

	let sticky = timeline_changed
		.then_async(|| joined_since(services, room_id, requester.user_id, since))
		.map(Option::unwrap_or_default)
		.then(async |joined| {
			let sticky_since = if joined { 0 } else { since };
			let sticky_pdus = read_sticky
				.then_async(|| load_sticky(sticky_since))
				.map(Option::unwrap_or_default)
				.await;

			(joined, sticky_pdus)
		});

	let receipt_events = gather_receipt_events(params, room_id);

	let (
		(since_shortstatehash, horizon_shortstatehash, current_shortstatehash),
		receipt_events,
		encrypted_room,
		(joined_since_last_sync, sticky_pdus),
	) = join4(
		join3(since_shortstatehash, horizon_shortstatehash, current_shortstatehash),
		receipt_events,
		encrypted_room,
		sticky,
	)
	.boxed() // erase region
	.await;

	Ok(RoomMetadata {
		since_shortstatehash: since_shortstatehash.flatten(),
		horizon_shortstatehash: horizon_shortstatehash.flat_ok(),
		current_shortstatehash: current_shortstatehash.transpose()?.flatten(),
		receipt_events,
		encrypted_room,
		joined_since_last_sync,
		sticky_pdus,
		now,
	})
}

/// Returns the state snapshot a joined room's entry is served from.
///
/// Current state may run ahead of the window, so a change racing this read is
/// sent early and again next round, never lost. A user removed meanwhile is owed
/// nothing later than the removal: they get the state at the window's end, or
/// none when that does not show them joined either. A snapshot whose membership
/// cannot be read stands, so a damaged one still reaches the caller's fallback.
async fn joined_shortstatehash(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	last_count: PduCount,
) -> Result<Option<ShortStateHash>> {
	let unless_left = |shortstatehash: ShortStateHash| {
		services
			.state_accessor
			.try_user_membership(shortstatehash, user_id)
			.inspect_err(inspect_debug_log)
			.map_ok_or(true, is_equal_to!(MembershipState::Join))
			.map(move |stands| stands.then_some(shortstatehash))
	};

	let current = services
		.state
		.get_room_shortstatehash(room_id)
		.map_err(|_| missing_room_state(room_id))
		.and_then(|current| unless_left(current).map(Ok))
		.await?;

	if current.is_some() {
		return Ok(current);
	}

	services
		.timeline
		.shortstatehash_after(room_id, last_count)
		.map(NotFound::present)
		.and_then(|window_end| {
			window_end
				.map_async(unless_left)
				.map(Option::flatten)
				.map(Ok)
		})
		.await
}

pub(super) async fn gather_user_metadata(
	Params { services, requester, since, filter, .. }: Params<'_>,
	room_id: &RoomId,
	window: &TimelineWindow,
	sticky_pdus: &[(PduCount, PduEvent)],
	receipt_events: &[(OwnedUserId, Raw<AnySyncEphemeralRoomEvent>)],
	encrypted_room: Option<bool>,
) -> UserMetadata {
	let sender_user = requester.user_id;
	let initial = since == 0;
	let lazy_load_options =
		[&filter.room.state.lazy_load_options, &filter.room.timeline.lazy_load_options];

	let lazy_loading_enabled = encrypted_room.is_some_and(is_false!())
		&& lazy_load_options
			.iter()
			.any(|opts| opts.is_enabled());

	let lazy_loading_context = &lazy_loading::Context {
		user_id: sender_user,
		device_id: requester.device_id,
		room_id,
		token: Some(since),
		options: Some(&filter.room.state.lazy_load_options),
		mode: lazy_loading::Mode::Update,
	};

	// Reset lazy loading because this is an initial sync
	let lazy_load_reset =
		initial.then_async(|| services.lazy_loading.reset(lazy_loading_context));

	lazy_load_reset.await;
	let witness = lazy_loading_enabled.then_async(|| {
		// MSC4354: the senders of sticky events are lazy-loaded as well.
		let witness: Witness = window
			.pdus
			.iter()
			.chain(sticky_pdus)
			.map(ref_at!(1))
			.map(Event::sender)
			.map(Into::into)
			.chain(receipt_events.iter().map(ref_at!(0)).cloned())
			.collect();

		services
			.lazy_loading
			.witness_retain(witness, lazy_loading_context)
	});

	// Busy rounds need these cursors too, to authorize an explicit zero count.
	let last_notification_read = services
		.pusher
		.last_notification_read(sender_user, room_id)
		.ok();

	let thread_last_reads = services
		.pusher
		.thread_last_notification_reads(sender_user, room_id);

	let ephemeral = &filter.room.ephemeral;
	let shows_private = shows_receipts(ephemeral, room_id) && ephemeral.matches(sender_user);
	let last_privateread_update = shows_private
		.then_async(|| {
			services
				.read_receipt
				.last_privateread_update(sender_user, room_id)
		})
		.unwrap_or_default();

	let ((last_privateread_update, last_notification_read, thread_last_reads), witness) = join(
		join3(last_privateread_update, last_notification_read, thread_last_reads),
		witness,
	)
	.await;

	UserMetadata {
		witness,
		last_notification_read,
		thread_last_reads,
		last_privateread_update,
	}
}

#[tracing::instrument(
	target = "tuwunel_api_client::sync::v3",
	name = "state",
	level = "trace",
	skip_all,
	fields(
	    full = %full_state,
	    after = ?state_after,
	    ss = ?since_shortstatehash,
	    hs = ?horizon_shortstatehash,
	    as = ?after_shortstatehash,
	    cs = %current_shortstatehash,
    )
)]
pub(super) async fn calculate_state_changes<'a>(
	services: &Services,
	sender_user: &UserId,
	room_id: &RoomId,
	StateChangeParams {
		full_state,
		state_after,
		since_shortstatehash,
		horizon_shortstatehash,
		after_shortstatehash,
		current_shortstatehash,
		joined_since_last_sync,
		hidden,
		witness,
		include_heroes,
	}: StateChangeParams<'a>,
) -> Result<StateChanges> {
	let incremental = !full_state && !joined_since_last_sync && since_shortstatehash.is_some();

	let horizon_shortstatehash = state_after
		.snapshot(after_shortstatehash, horizon_shortstatehash)
		.unwrap_or(current_shortstatehash);

	let since_shortstatehash = since_shortstatehash.unwrap_or(horizon_shortstatehash);
	let unchanged = since_shortstatehash == horizon_shortstatehash;

	let lazy = witness.is_some_and(|witness| {
		witness
			.iter()
			.any(|user_id| user_id != sender_user)
	});

	// An incremental sync of an unchanged room reads its state for lazy members alone.
	let reads_state = !incremental || !unchanged || lazy;
	let resolved = reads_state
		.then_async(|| {
			services
				.state_accessor
				.resolve(horizon_shortstatehash)
		})
		.unwrap_or_else(|| horizon_shortstatehash.into())
		.await;

	let horizon = Base::from(&resolved);
	let since = if unchanged {
		horizon
	} else {
		since_shortstatehash.into()
	};

	let state_get_shorteventid = |user_id: &'a UserId| {
		services
			.state_accessor
			.state_get_shortid(horizon, &StateEventType::RoomMember, user_id.as_str())
			.ok()
	};

	let get_pdu = |shorteventid: ShortEventId| {
		services
			.timeline
			.get_pdu_from_shorteventid(shorteventid)
			.ok()
	};

	let lazy_state_ids = witness.map_async(|witness| {
		witness
			.iter()
			.stream()
			.ready_filter(|&user_id| user_id != sender_user)
			.broad_filter_map(|user_id| state_get_shorteventid(user_id))
			.into_future()
	});

	let state_diff_ids = incremental.then_async(|| {
		services
			.state_accessor
			.state_added_keyed((since, horizon))
			.boxed() // Unpin for into_future
			.into_future()
	});

	// Only the lazy filter looks at keys, so a dump without a witness passes none.
	let current_state_ids = incremental.is_false().then_async(|| {
		if witness.is_some() {
			services
				.state_accessor
				.state_full_keyed(horizon)
				.map_ok(|(key, shorteventid)| (Some(key), shorteventid))
				.left_stream()
		} else {
			services
				.state_accessor
				.state_full_shorteventids(horizon)
				.map_ok(|shorteventid| (None, shorteventid))
				.right_stream()
		}
		.boxed() // Unpin for into_future
		.into_future()
	});

	// Full dump is strict; the delta relaxes the member filter under MSC4222.
	let after = state_after.requested();
	let state_events = current_state_ids
		.stream()
		.map_ok(|ids| (false, ids))
		.chain(
			state_diff_ids
				.stream()
				.map(move |(key, shorteventid)| Ok((after, (Some(key), shorteventid)))),
		)
		.ready_try_filter_map(|(after, (key, shorteventid))| {
			Ok(lazy_filter(sender_user, witness, key.as_ref(), after).then_some(shorteventid))
		})
		.broad_and_then(|shorteventid| get_pdu(shorteventid).map(Ok))
		.ready_try_filter_map(Result::Ok)
		.try_collect::<Vec<_>>();

	let lazy_members = lazy_state_ids
		.stream()
		.broad_filter_map(get_pdu)
		.collect::<Vec<_>>()
		.map(Ok);

	let (state_events, lazy_members) = try_join(state_events, lazy_members).await?;

	let send_member_counts = state_events
		.iter()
		.chain(lazy_members.iter())
		.chain(hidden)
		.any(|event| *event.kind() == RoomMember);

	let member_counts = send_member_counts
		.then_async(|| calculate_counts(services, room_id, sender_user, include_heroes));

	let (joined_member_count, invited_member_count, heroes) =
		member_counts.await.unwrap_or((None, None, None));

	Ok(StateChanges {
		heroes,
		joined_member_count,
		invited_member_count,
		state_events,
		lazy_members,
	})
}

/// Reports whether a sync sends a state entry, given its key when one was read.
///
/// Every entry is sent without a witness, so its key is not needed then. Under
/// one, an entry given without its key is left out. Of the member events only the
/// sender's is sent. An MSC4222 delta also sends those of users the witness does
/// not cover.
pub(super) fn lazy_filter(
	sender_user: &UserId,
	witness: Option<&Witness>,
	key: Option<&TypeStateKey>,
	after: bool,
) -> bool {
	let Some(witness) = witness else {
		return true;
	};

	let Some((event_type, state_key)) = key else {
		return false;
	};

	// An MSC4222 delta also keeps changed members the witness will not re-add
	// (lazy_state_ids covers witnessed ones), avoiding both a miss and a duplicate.
	*event_type != StateEventType::RoomMember
		|| state_key == sender_user.as_str()
		|| (after && <&UserId>::try_from(state_key.as_str()).is_ok_and(|u| !witness.contains(u)))
}

async fn calculate_counts(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
	include_heroes: bool,
) -> (Option<u64>, Option<u64>, Option<Vec<OwnedUserId>>) {
	let joined_member_count = services
		.state_cache
		.room_joined_count(room_id)
		.unwrap_or(0);

	let invited_member_count = services
		.state_cache
		.room_invited_count(room_id)
		.unwrap_or(0);

	let (joined_member_count, invited_member_count) =
		join(joined_member_count, invited_member_count).await;

	let small_room = joined_member_count.saturating_add(invited_member_count) <= 5;

	let heroes = services
		.config
		.client
		.sync
		.calculate_heroes
		.and_is(include_heroes)
		.and_is(small_room)
		.then_async(|| calculate_heroes(services, room_id, sender_user));

	(Some(joined_member_count), Some(invited_member_count), heroes.await)
}

/// Selects up to five room members for the room summary.
///
/// The requesting user and members excluded by the hero filter are omitted.
pub async fn calculate_heroes(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
) -> Vec<OwnedUserId> {
	const LIMIT: usize = 5;

	services
		.state_accessor
		.room_state_type_pdus(room_id, &StateEventType::RoomMember)
		.ready_filter_map(Result::ok)
		.filter_map(|pdu| filter_hero(services, room_id, sender_user, pdu))
		.take(LIMIT)
		.collect::<Vec<_>>()
		.await
}

async fn filter_hero<Pdu: Event>(
	services: &Services,
	room_id: &RoomId,
	sender_user: &UserId,
	pdu: Pdu,
) -> Option<OwnedUserId> {
	let user_id = pdu.state_key().map(TryInto::try_into).flat_ok()?;

	if user_id == sender_user {
		return None;
	}

	let Ok(content): Result<RoomMemberEventContent, _> = pdu.get_content() else {
		return None;
	};

	// The membership was and still is invite or join
	if !matches!(content.membership, MembershipState::Join | MembershipState::Invite) {
		return None;
	}

	// The join read leads; a joined hero settles it before the invite read.
	let is_hero = services
		.state_cache
		.is_joined(user_id, room_id)
		.await
		|| services
			.state_cache
			.is_invited(user_id, room_id)
			.await;

	is_hero.then(|| user_id.to_owned())
}
