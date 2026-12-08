//! Delivers a federated state event whose state brings thousands of members.
//!
//! A public room names a predecessor that was never created, where sixteen
//! local users, not yet members, hold a tag and an `m.direct` list naming it.
//! Five thousand remote joins and those sixteen local ones are signed and held
//! as outliers, and the room's last event, a message, is recorded as having
//! them all in its state. The load delivers a state event of the creator's on
//! that message through the federation handler, so resolving the room's state
//! against it adds every held member, and their replay copies the local users'
//! predecessor data.
//!
//! The write counters' growth over the delivery is divided by the state cells
//! it adds.

use std::{borrow::Borrow, future::ready, iter::once, sync::Arc, time::Instant};

use futures::{StreamExt, TryStreamExt};
use serde_json::{Map, Value, json};
use tuwunel_core::{
	Err, Result,
	arrayvec::ArrayString,
	err,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId,
		RoomVersionId, UserId,
		events::{
			GlobalAccountDataEventType, RoomAccountDataEventType,
			room::{
				create::{PreviousRoom, RoomCreateEventContent},
				message::RoomMessageEventContent,
			},
		},
		serde::Raw,
	},
	utils::{
		BoolExt,
		stream::{IterStream, TryBroadbandExt, TryWidebandExt},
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
	room::{append_event, create_room_with, create_user},
	spawn_all,
};

/// The remote members the delivery's state brings, as many as `large_join`
/// forces.
const REMOTE: usize = 5000;

/// The local users the delivery's state joins for the first time, each with
/// data in the predecessor.
const LOCAL: usize = 16;

/// Every member the delivery's state adds.
const REPLAYED: usize = REMOTE + LOCAL;

/// The state cells the delivery adds: one per replayed member, and the
/// anchor's own.
const CELLS: usize = REPLAYED + 1;

/// Members joined once the delivery's state is in, the creator included.
const AFTER_DELIVERY: usize = REPLAYED + 1;

/// The tag each local first-joiner holds on the predecessor.
const TAG: &str = "u.bench";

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

	if !copied(services, &room_id, &locals).await? {
		return Err!("A local first-joiner lacks a copy of the predecessor's data.");
	}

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
		let server = services.globals.server_name();
		let predecessor = RoomId::parse(format!("!predecessor:{server}"))?;
		let create = RoomCreateEventContent {
			predecessor: Some(PreviousRoom::new(predecessor.clone(), None)),
			..RoomCreateEventContent::new_v11()
		};

		let room_id = create_room_with(services, &creator, create).await?;

		// Each is the whole event, as a client's own write stores it.
		let counterpart = creator.as_str();
		let tag = json!({ "type": "m.tag", "content": { "tags": { TAG: {} } } });
		let direct = json!({ "type": "m.direct", "content": { counterpart: [predecessor] } });
		let local = async |index: usize| {
			let user = create_user(services, &localpart('p', index)).await?;

			give_predecessor_data(services, &predecessor, &user, &tag, &direct).await?;

			Ok(user)
		};

		let locals: Vec<OwnedUserId> = (0..LOCAL)
			.try_stream()
			.wide_and_then(local)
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

/// Gives `user` the predecessor's tag and `m.direct` list.
///
/// Each of `tag` and `direct` is a whole account-data event, its `type` and its
/// `content`.
#[tracing::instrument(level = "debug", skip_all)]
async fn give_predecessor_data(
	services: &Services,
	predecessor: &RoomId,
	user: &UserId,
	tag: &Value,
	direct: &Value,
) -> Result {
	let direct_type = GlobalAccountDataEventType::Direct
		.to_cow_str()
		.into();

	services
		.account_data
		.update(Some(predecessor), user, RoomAccountDataEventType::Tag, tag)
		.await?;

	services
		.account_data
		.update(None, user, direct_type, direct)
		.await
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

/// Reports whether each of `users` holds the predecessor's tag in the room and
/// an `m.direct` list naming the room.
///
/// A user missing either does not; a failed read fails the check.
#[tracing::instrument(level = "debug", skip_all)]
async fn copied<'a, Users>(services: &Services, room_id: &RoomId, users: Users) -> Result<bool>
where
	Users: IntoIterator<Item = &'a OwnedUserId> + Send,
	Users::IntoIter: Send,
{
	users
		.into_iter()
		.try_stream()
		.broad_and_then(async |user| holds_copies(services, room_id, user).await)
		.try_all(ready)
		.await
}

/// Reports whether `user` holds the predecessor's tag in the room and an
/// `m.direct` list naming the room.
async fn holds_copies(services: &Services, room_id: &RoomId, user: &UserId) -> Result<bool> {
	let tags: Option<Value> = services
		.account_data
		.get_room(room_id, user, RoomAccountDataEventType::Tag)
		.await
		.optional()?;

	let tagged = tags.is_some_and(|tags| tags["content"]["tags"][TAG].is_object());

	Ok(tagged && lists_room(services, room_id, user).await?)
}

/// Reports whether one of `user`'s `m.direct` lists names the room.
async fn lists_room(services: &Services, room_id: &RoomId, user: &UserId) -> Result<bool> {
	let direct: Option<Value> = services
		.account_data
		.get_global(user, GlobalAccountDataEventType::Direct)
		.await
		.optional()?;

	Ok(direct.is_some_and(|direct| {
		direct["content"]
			.as_object()
			.into_iter()
			.flat_map(Map::values)
			.filter_map(Value::as_array)
			.flatten()
			.any(|listed| listed.as_str() == Some(room_id.as_str()))
	}))
}
