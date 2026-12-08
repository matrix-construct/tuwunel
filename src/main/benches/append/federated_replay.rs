//! Delivers a federated state event whose state brings thousands of members.
//!
//! In a public room, five thousand remote joins and sixteen joins of local
//! users, not yet members, are signed and held as outliers, and the room's last
//! event, a message, is recorded as having them all in its state. The load
//! delivers a state event of the creator's on that message through the
//! federation handler, so resolving the room's state against it adds every held
//! member.
//!
//! The write counters' growth over the delivery is divided by the state cells
//! it adds.

use std::{borrow::Borrow, iter::once, sync::Arc, time::Instant};

use futures::{StreamExt, TryStreamExt};
use tuwunel_core::{
	Err, Result,
	arrayvec::ArrayString,
	err,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId,
		RoomVersionId, UserId, events::room::message::RoomMessageEventContent, serde::Raw,
	},
	utils::{
		BoolExt,
		stream::{IterStream, TryWidebandExt},
		string::format_array_string,
	},
};
use tuwunel_matrix::{
	StateKey,
	pdu::{PduBuilder, into_outgoing_federation},
};
use tuwunel_service::{Services, rooms::state_compressor::CompressedState};

use crate::{
	join_one,
	large_join::{State, hold, join_positions, joining, member},
	measure::{
		Staging, between, growth_fields, hold_span, latency_fields, obligation_fields,
		observe_holds, peak_rss_field, read_counts, split_holds_within, staging,
	},
	observe::observe_backlog,
	room::{append_event, create_room, create_user},
	spawn_all,
};

/// The remote members the delivery's state brings, as many as `large_join`
/// forces.
const REMOTE: usize = 5000;

/// The local users the delivery's state joins for the first time.
const LOCAL: usize = 16;

/// Every member the delivery's state adds.
const REPLAYED: usize = REMOTE + LOCAL;

/// The state cells the delivery adds: one per replayed member, and the
/// anchor's own.
const CELLS: usize = REPLAYED + 1;

/// Members joined once the delivery's state is in, the creator included.
const AFTER_DELIVERY: usize = REPLAYED + 1;

const ANCHOR_TYPE: &str = "org.tuwunel.bench.anchor";

const ROOM_VERSION: RoomVersionId = RoomVersionId::V11;

/// An account's localpart: a letter and a two-digit index under 32.
type Localpart = ArrayString<3>;

/// The anchor's event id and its signed outgoing form.
type SignedAnchor = (OwnedEventId, CanonicalJsonObject);

struct Fixture {
	room_id: OwnedRoomId,

	/// The local users the delivery's state joins.
	locals: Vec<OwnedUserId>,

	/// The cells of the state recorded at the anchor's prev.
	state_events: usize,

	anchor: SignedAnchor,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn federated_replay(services: &Arc<Services>) -> Result<String> {
	let Fixture { room_id, locals, state_events, anchor } = Fixture::build(services).await?;

	// The fixture's effects drain first, so what the load leaves is its own.
	observe_backlog(services).await?;

	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let delivering = deliver(Arc::clone(services), room_id.clone(), anchor);
	let delivering = spawn_all(services, once(delivering));
	let (started, ended) = join_one(delivering).await?;

	// The load's effects drain before the counters are read, so the runner's writes count.
	observe_backlog(services).await?;

	let after = read_counts(services)?;

	expect_joined(services, &room_id, AFTER_DELIVERY).await?;

	let positions = join_positions(services, &room_id, replayed(&locals)).await?;
	let (members, others) = split_holds_within(&holds, started, ended, &positions);

	if members.len() != REPLAYED {
		return Err!("The delivery timed {} member permits, not {REPLAYED}.", members.len());
	}

	let Staging { longest_us, staged_us } = staging(&members);
	let commit_us = hold_span(&members);
	let tail_us = commit_us.saturating_sub(staged_us);
	let deliver_us = between(started, ended).as_micros();
	let obligations = obligation_fields(services).await?;
	let replay = format!(
		"replay_staged_us={staged_us} replay_commit_us={commit_us} replay_tail_us={tail_us} \
		 permit_max_us={longest_us}"
	);

	let report = [
		format!("state_events={state_events} deliver_us={deliver_us}"),
		replay,
		latency_fields("permit", members.iter().map(|hold| hold.held)),
		latency_fields("other_permit", others.iter().map(|hold| hold.held)),
		growth_fields(&before, &after, CELLS),
		obligations,
		peak_rss_field()?,
	]
	.join(" ");

	Ok(report)
}

impl Fixture {
	/// Builds the room, its held members and the anchor before the clock
	/// starts.
	///
	/// The room's last event is a message whose recorded state holds every held
	/// member; the anchor is signed on it and not stored.
	#[tracing::instrument(level = "debug", skip_all)]
	async fn build(services: &Services) -> Result<Self> {
		let creator = create_user(services, "creator").await?;
		let room_id = create_room(services, &creator).await?;
		let locals: Vec<OwnedUserId> = (0..LOCAL)
			.try_stream()
			.wide_and_then(async |index| create_user(services, &localpart('p', index)).await)
			.try_collect()
			.await?;

		let shortstatehash = services
			.state
			.get_room_shortstatehash(&room_id)
			.await?;

		let current = services
			.state_accessor
			.state_full_ids_strict(shortstatehash);

		let held = replayed(&locals)
			.map(|user| user.map(joining))
			.stream()
			.and_then(|held| hold(services, &room_id, held));

		let state: State = current.chain(held).try_collect().await?;
		let message = RoomMessageEventContent::text_plain("before the anchor");
		let prev =
			append_event(services, &room_id, &creator, PduBuilder::timeline(&message)).await?;

		associate(services, &room_id, &prev, &state).await?;

		let anchor = anchor(services, &room_id, &creator).await?;

		Ok(Self {
			room_id,
			locals,
			state_events: state.len(),
			anchor,
		})
	}
}

fn localpart(letter: char, index: usize) -> Localpart {
	format_array_string(format_args!("{letter}{index:02}"))
}

fn replayed(locals: &[OwnedUserId]) -> impl Iterator<Item = Result<OwnedUserId>> + Send + '_ {
	(0..REMOTE)
		.map(member)
		.chain(locals.iter().cloned().map(Ok))
}

/// Records `state` as the state before `event_id`.
///
/// A federated event whose one prev is `event_id` arrives over this state.
#[tracing::instrument(level = "debug", skip_all)]
async fn associate(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	state: &State,
) -> Result {
	let cells = state
		.iter()
		.map(|(key, cell)| (key, cell.borrow()));

	let compressed: CompressedState = services
		.state_compressor
		.compress_state_events(cells)
		.collect()
		.await;

	services
		.state
		.set_event_state(event_id, room_id, Arc::new(compressed))
		.await?;

	Ok(())
}

/// Signs the anchor on the room's last event, its one prev, and returns its
/// outgoing form.
///
/// Nothing is stored, so the federation handler meets an event this server
/// has never seen.
#[tracing::instrument(level = "debug", skip_all)]
async fn anchor(services: &Services, room_id: &RoomId, creator: &UserId) -> Result<SignedAnchor> {
	let content = Raw::new(&CanonicalJsonObject::new())?;
	let builder = PduBuilder {
		event_type: ANCHOR_TYPE.into(),
		content,
		state_key: Some(StateKey::new()),
		..PduBuilder::default()
	};

	let state_lock = services.state.mutex.lock(room_id).await;
	let (event, json) = services
		.timeline
		.create_hash_and_sign_event(builder, creator, room_id, &state_lock)
		.await?;

	Ok((event.event_id, into_outgoing_federation(json, &ROOM_VERSION)))
}

/// Hands the anchor to the federation handler, and returns when the handler
/// was called and when it returned.
///
/// It runs as a task of its own: it seldom yields while it replays the
/// members, so on the caller's task it would hold up any work beside it until
/// its end.
#[tracing::instrument(level = "debug", skip_all)]
async fn deliver(
	services: Arc<Services>,
	room_id: OwnedRoomId,
	(event_id, json): SignedAnchor,
) -> Result<(Instant, Instant)> {
	let origin = services.globals.server_name();
	let started = Instant::now();
	let handled = services
		.event_handler
		.handle_incoming_pdu(origin, &room_id, &event_id, json, true)
		.await?;

	let ended = Instant::now();

	if handled.is_none() {
		return Err!("The anchor {event_id} was not accepted.");
	}

	Ok((started, ended))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn expect_joined(services: &Services, room_id: &RoomId, expected: usize) -> Result {
	let joined = services
		.state_cache
		.room_joined_count(room_id)
		.await?;

	BoolExt::ok_or_else(joined == u64::try_from(expected)?, || {
		err!("The room has {joined} members joined, not {expected}.")
	})
}
