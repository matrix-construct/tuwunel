//! Times a forced state install that brings thousands of members.
//!
//! A public room's state grows by five thousand remote members and a thousand
//! other state events, all signed and stored as outliers before the clock
//! starts. The clock covers the forced install under the room's state lock,
//! where each member forced takes a permit of its own; the members' permits
//! are told from the install's others by the join positions they recorded.
//! Beside it, a user alone in an unrelated room runs incremental syncs.

use std::{borrow::Borrow, collections::BTreeSet, iter::once, sync::Arc, time::Instant};

use futures::{Stream, StreamExt, TryStreamExt, future::join};
use tokio::sync::watch::channel;
use tuwunel_core::{
	Err, Result,
	ruma::{
		CanonicalJsonObject, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
		events::{
			StateEventType,
			room::member::{MembershipState, RoomMemberEventContent},
		},
		serde::Raw,
	},
	smallstr::SmallString,
	utils::{
		stream::{IterStream, TryBroadbandExt},
		string::{format_small_string, to_small_string},
	},
};
use tuwunel_matrix::{StateKey, pdu::PduBuilder};
use tuwunel_service::{
	Services,
	rooms::{
		short::ShortStateKey,
		state_compressor::{CompressedState, HashSetCompressStateEvent},
	},
};

use crate::{
	measure::{
		Staging, growth_fields, hold_span, latency_fields, observe_holds, peak_rss_field,
		read_counts, split_holds_within, staging,
	},
	observe::{opening_since, sync_latencies},
	room::{create_room, create_user, quiet_client},
	spawn_all,
};

const MEMBERS: usize = 5000;

const SEEDS: usize = 1000;

/// Every forced member belongs to this server.
const REMOTE: &str = "remote.invalid";

const SEED_TYPE: &str = "org.tuwunel.bench.seed";

/// Each held event names its sender, the state cell it will occupy (its type
/// and state key) and its content.
pub(crate) type Held = (OwnedUserId, StateEventType, StateKey, PduBuilder);

/// The room's full state after the join holds one event per state cell.
pub(crate) type State = Vec<(ShortStateKey, OwnedEventId)>;

/// A forced member's user id, `@m0000:remote.invalid`, fits inline.
type UserIdBuf = SmallString<[u8; 32]>;

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn large_join(services: &Arc<Services>, base: &str) -> Result<String> {
	let creator = create_user(services, "creator").await?;
	let room_id = create_room(services, &creator).await?;
	let held = held(&creator)?
		.stream()
		.and_then(|held| hold(services, &room_id, held));

	let state = grown_state(services, &room_id, held).await?;
	let state_events = state.len();
	let quiet = quiet_client(services, base).await?;
	let since = opening_since(&quiet).await?;
	let (finish, finished) = channel(false);
	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let installing = install(Arc::clone(services), room_id.clone(), state);
	let installs = spawn_all(services, once(installing));
	let timed = async {
		let installed = installs.join_all().await.into_iter().next();

		finish.send_replace(true);
		installed.expect("one install was spawned")
	};

	let (installed, syncs) = join(timed, sync_latencies(&quiet, since, &finished)).await;
	let ((started, ended), syncs) = (installed?, syncs?);
	let after = read_counts(services)?;
	let joined = services
		.state_cache
		.room_joined_count(&room_id)
		.await?;

	if joined != u64::try_from(MEMBERS.saturating_add(1))? {
		return Err!("The install left {joined} members joined, not {MEMBERS} and the creator.");
	}

	let positions = join_positions(services, &room_id, (0..MEMBERS).map(member)).await?;
	let (members, others) = split_holds_within(&holds, started, ended, &positions);

	if members.len() != MEMBERS {
		return Err!("The install timed {} member permits, not {MEMBERS}.", members.len());
	}

	let install_us = ended
		.saturating_duration_since(started)
		.as_micros();

	let Staging { longest_us, staged_us } = staging(&members);

	let report = [
		format!("state_events={state_events} install_us={install_us}"),
		latency_fields("permit", members.iter().map(|hold| hold.held)),
		format!("permit_span_us={}", hold_span(&members)),
		format!("permit_max_us={longest_us} permit_staged_us={staged_us}"),
		latency_fields("other_permit", others.iter().map(|hold| hold.held)),
		latency_fields("sync", syncs),
		growth_fields(&before, &after, MEMBERS.saturating_add(SEEDS)),
		peak_rss_field()?,
	]
	.join(" ");

	Ok(report)
}

fn held(creator: &UserId) -> Result<impl Iterator<Item = Result<Held>> + '_> {
	let members = (0..MEMBERS).map(|index| member(index).map(joining));
	let content = Raw::new(&CanonicalJsonObject::new())?;
	let seeds = (0..SEEDS).map(move |index| {
		let state_key: StateKey = to_small_string(index);
		let builder = PduBuilder {
			event_type: SEED_TYPE.into(),
			content: content.clone(),
			state_key: Some(state_key.clone()),
			..PduBuilder::default()
		};

		Ok((creator.to_owned(), SEED_TYPE.into(), state_key, builder))
	});

	Ok(members.chain(seeds))
}

/// Collects the room's current state and the cells `held` adds to it, each entry
/// under its short state key.
///
/// The current state's keys are looked up here, before any clock starts, and
/// ahead of the first held cell.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn grown_state<Cells>(
	services: &Services,
	room_id: &RoomId,
	held: Cells,
) -> Result<State>
where
	Cells: Stream<Item = Result<(ShortStateKey, OwnedEventId)>> + Send,
{
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.await?
		.into_iter()
		.try_stream()
		.broad_and_then(async |((event_type, state_key), event_id)| {
			let shortstatekey = services
				.short
				.get_shortstatekey(&event_type, &state_key)
				.await?;

			Ok((shortstatekey, event_id))
		})
		.chain(held)
		.try_collect()
		.await
}

/// Returns the forced member numbered `index`, `@m0000:remote.invalid` for the
/// first.
pub(crate) fn member(index: usize) -> Result<OwnedUserId> {
	let user: UserIdBuf = format_small_string(format_args!("@m{index:04}:{REMOTE}"));

	Ok(UserId::parse(user.as_str())?)
}

/// Builds `user`'s join, to be held for the member's state cell.
///
/// The event is not yet signed; `hold` signs it and stores it as an outlier.
pub(crate) fn joining(user: OwnedUserId) -> Held {
	let state_key: StateKey = user.as_str().into();
	let content = RoomMemberEventContent::new(MembershipState::Join);
	let builder = PduBuilder::state(user.as_str(), &content);

	(user, StateEventType::RoomMember, state_key, builder)
}

/// Signs one event on the room's head and stores it as an outlier.
///
/// The head does not move, since nothing is appended, so every held event
/// shares it.
pub(crate) async fn hold(
	services: &Services,
	room_id: &RoomId,
	(sender, event_type, state_key, builder): Held,
) -> Result<(ShortStateKey, OwnedEventId)> {
	let state_lock = services.state.mutex.lock(room_id).await;
	let (event, json) = services
		.timeline
		.create_hash_and_sign_event(builder, &sender, room_id, &state_lock)
		.await?;

	services
		.timeline
		.add_pdu_outlier(&event.event_id, &json);

	let shortstatekey = services
		.short
		.get_or_create_shortstatekey(&event_type, &state_key)
		.await?;

	Ok((shortstatekey, event.event_id))
}

/// Forces `state` onto the room under its state lock, and returns when the
/// install started and ended.
///
/// The force rebuilds the room's member counts itself, so no recount follows
/// it. It runs as a task of its own: it seldom yields, so beside the syncs on
/// one task it would run to its end before the first sync.
#[tracing::instrument(level = "debug", skip_all)]
async fn install(
	services: Arc<Services>,
	room_id: OwnedRoomId,
	state: State,
) -> Result<(Instant, Instant)> {
	let started = Instant::now();
	let state_lock = services.state.mutex.lock(&room_id).await;
	let events = state
		.iter()
		.map(|(key, event_id)| (key, event_id.borrow()));

	let compressed: CompressedState = services
		.state_compressor
		.compress_state_events(events)
		.try_collect()
		.await?;

	drop(state);

	let HashSetCompressStateEvent { shortstatehash, added, removed } = services
		.state_compressor
		.save_state(&room_id, Arc::new(compressed))
		.await?;

	services
		.state
		.force_state(&room_id, shortstatehash, &added, &state_lock)
		.await?;

	// Inside the timed span: releasing the sets is part of the install's work.
	drop((added, removed));

	Ok((started, Instant::now()))
}

/// Returns the join position recorded for each of `users` in the room.
///
/// A forced join records its permit's id as its position, so for the members
/// a state move forced these are the ids of their permits. The first user that
/// fails to build fails the call.
pub(crate) async fn join_positions<Users>(
	services: &Services,
	room_id: &RoomId,
	users: Users,
) -> Result<BTreeSet<u64>>
where
	Users: Iterator<Item = Result<OwnedUserId>> + Send,
{
	users
		.stream()
		.broad_and_then(async |user| {
			services
				.state_cache
				.get_joined_count(room_id, &user)
				.await
		})
		.try_collect()
		.await
}
