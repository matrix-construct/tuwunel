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
//! Beside the delivery the quiet user appends messages to its own room, pausing
//! a millisecond before each, and syncs back to back; each message is timed from
//! its append's return to the first sync whose `next_batch` count reaches the
//! message's count, and the syncs whose timeline left messages out are counted.
//! Then 32 local users join the room one at a time. The write counters' growth
//! over the delivery is divided by the state cells it adds and the messages
//! together.

use std::{
	collections::BTreeSet,
	future::ready,
	iter::once,
	sync::Arc,
	time::{Duration, Instant},
};

use futures::{TryStreamExt, future::join3, stream::try_unfold};
use serde_json::{Map, Value, json};
use tokio::{
	sync::watch::{Receiver, channel},
	time::sleep,
};
use tuwunel_core::{
	Err, Result,
	arrayvec::ArrayString,
	err,
	itertools::process_results,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId,
		RoomVersionId, UserId,
		events::{
			GlobalAccountDataEventType, RoomAccountDataEventType,
			room::{
				create::{PreviousRoom, RoomCreateEventContent},
				member::{MembershipState, RoomMemberEventContent},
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
use tuwunel_service::Services;

use crate::{
	join_one,
	large_join::{State, grown_state, hold, join_positions, joining, member},
	measure::{
		OwnHolds, Staging, backlog_fields, between, growth_fields, hold_span, holds_by_id,
		latency_fields, latency_max_fields, obligation_fields, observe_holds, peak_rss_field,
		read_counts, split_holds_within, staging,
	},
	observe::{Synced, observe_backlog, opening_since, seen_at, sync_frontiers},
	room::{
		Counted, Quiet, append_event, counted_append, create_room_with, create_user, quiet_room,
	},
	sign::sign,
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

/// The local users who join one at a time after the delivery.
const JOINERS: usize = 32;

/// Members joined once the delivery's state is in, the creator included.
const AFTER_DELIVERY: usize = REPLAYED + 1;

/// Members joined once every joiner is in.
const AFTER_JOINS: usize = AFTER_DELIVERY + JOINERS;

/// The tag each local first-joiner holds on the predecessor.
const TAG: &str = "u.bench";

const ANCHOR_TYPE: &str = "org.tuwunel.bench.anchor";

const ROOM_VERSION: RoomVersionId = RoomVersionId::V11;

const WRITE_PAUSE: Duration = Duration::from_millis(1);

/// An account's localpart: a letter and a two-digit index under 32.
type Localpart = ArrayString<3>;

/// The anchor's event id and its signed outgoing form.
type SignedAnchor = (OwnedEventId, CanonicalJsonObject);

struct Fixture {
	room_id: OwnedRoomId,

	/// The local users the delivery's state joins.
	locals: Vec<OwnedUserId>,

	/// The local users who join after the delivery.
	joiners: Vec<OwnedUserId>,

	/// The cells of the state recorded at the anchor's prev.
	state_events: usize,

	anchor: SignedAnchor,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn federated_replay(services: &Arc<Services>, base: &str) -> Result<String> {
	let Fixture {
		room_id,
		locals,
		joiners,
		state_events,
		anchor,
	} = Fixture::build(services).await?;

	let Quiet { client, user_id, room_id: quiet_room_id } = quiet_room(services, base).await?;
	let since = opening_since(&client).await?;

	// The fixture's effects drain first, so what the load leaves is its own.
	observe_backlog(services).await?;

	let holds = observe_holds(services);
	let before = read_counts(services)?;
	let (finish, finished) = channel(false);
	let (publish_last, last) = channel(None);
	let delivering = deliver(Arc::clone(services), room_id.clone(), anchor);
	let delivering = spawn_all(services, once(delivering));
	let writing = write(Arc::clone(services), user_id, quiet_room_id.clone(), finished);
	let writing = spawn_all(services, once(writing));
	let delivered = async {
		let delivered = join_one(delivering).await;

		finish.send_replace(true);
		delivered
	};

	let written = async {
		let written = join_one(writing).await;

		// A failed writer publishes a count every sync reaches, so the syncs end too.
		let last_count = written
			.as_deref()
			.ok()
			.and_then(<[_]>::last)
			.map_or(0, |newest| newest.count);

		publish_last.send_replace(Some(last_count));
		written
	};

	let syncs = sync_frontiers(&client, since, &quiet_room_id, &last);
	let (delivered, written, synced) = join3(delivered, written, syncs).await;
	let ((started, ended), written, synced) = (delivered?, written?, synced?);

	// The load's effects drain before the counters are read, so the runner's writes count.
	observe_backlog(services).await?;

	let after = read_counts(services)?;

	if written.is_empty() {
		return Err!("The writer appended nothing during the delivery.");
	}

	expect_joined(services, &room_id, AFTER_DELIVERY).await?;

	if !copied(services, &room_id, &locals).await? {
		return Err!("A local first-joiner lacks a copy of the predecessor's data.");
	}

	let positions = join_positions(services, &room_id, replayed(&locals)).await?;
	let (members, others) = split_holds_within(&holds, started, ended, &positions);

	if members.len() != REPLAYED {
		return Err!("The delivery timed {} member permits, not {REPLAYED}.", members.len());
	}

	let visible = process_results(
		written
			.iter()
			.map(|written| visible(&synced, written)),
		|samples| latency_max_fields("visible", samples),
	)?;

	let joins = join_each(services, &room_id, &joiners).await?;
	let backlog = observe_backlog(services).await?;

	expect_joined(services, &room_id, AFTER_JOINS).await?;

	let counts: BTreeSet<u64> = joins.iter().map(|joined| joined.count).collect();
	let own = holds_by_id(&holds, &counts);
	let join_permits =
		process_results(joins.iter().map(|joined| own_hold(&own, joined)), |samples| {
			latency_max_fields("join_permit", samples)
		})?;

	let Staging { longest_us, staged_us } = staging(&members);
	let commit_us = hold_span(&members);
	let tail_us = commit_us.saturating_sub(staged_us);
	let deliver_us = between(started, ended).as_micros();
	let appends = written
		.iter()
		.map(|written| between(written.started, written.returned));

	let join_appends = joins
		.iter()
		.map(|joined| between(joined.started, joined.returned));

	let limited = synced
		.iter()
		.filter(|synced| synced.limited)
		.count();

	let last_join = joins.last().map(|joined| joined.returned);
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
		latency_fields("sync", synced.iter().map(|synced| synced.latency)),
		format!("sync_limited_n={limited}"),
		visible,
		latency_fields("append", appends),
		latency_max_fields("join", join_appends),
		join_permits,
		backlog_fields(last_join, &backlog),
		growth_fields(&before, &after, written.len().saturating_add(CELLS)),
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

		let joiners: Vec<OwnedUserId> = (0..JOINERS)
			.try_stream()
			.wide_and_then(async |index| create_user(services, &localpart('j', index)).await)
			.try_collect()
			.await?;

		let held = replayed(&locals)
			.map(|user| user.map(joining))
			.stream()
			.and_then(|held| hold(services, &room_id, held));

		let state = grown_state(services, &room_id, held).await?;
		let message = RoomMessageEventContent::text_plain("before the anchor");
		let prev =
			append_event(services, &room_id, &creator, PduBuilder::timeline(&message)).await?;

		associate(services, &room_id, &prev, &state).await?;

		let anchor = anchor(services, &room_id, &creator).await?;

		Ok(Self {
			room_id,
			locals,
			joiners,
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

/// Records `state` as the state before `event_id`, in a side version as the
/// receive path does.
///
/// A federated event whose one prev is `event_id` arrives over this state, which
/// must differ from the room's for its delivery to add anything.
#[tracing::instrument(level = "debug", skip_all)]
async fn associate(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	state: &State,
) -> Result {
	let tail = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let cells = services
		.short
		.get_or_create_short_state(state)
		.await?;

	let grouped = services
		.manifold
		.prepare_group(room_id, tail, cells)
		.await?
		.ok_or_else(|| err!("The state before {event_id} is the room's own."))?;

	let shorteventid = services.short.get_shorteventid(event_id).await?;
	let (txn, before, count) = services
		.manifold
		.stage_group(services.db.txn(), grouped);

	txn.execute();
	drop(count);

	services.db["shorteventid_shortstatehash"]
		.insert(&shorteventid.to_be_bytes(), before.to_be_bytes());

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

	let (event, json) = sign(services, creator, room_id, builder).await?;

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

/// After each `WRITE_PAUSE`, appends a message to the quiet user's room unless
/// `finished` is true.
///
/// It runs as a task of its own, so its appends do not hold up the syncs
/// watching for them. An append under way when `finished` turns true still
/// completes.
#[tracing::instrument(level = "debug", skip_all)]
async fn write(
	services: Arc<Services>,
	writer: OwnedUserId,
	room_id: OwnedRoomId,
	finished: Receiver<bool>,
) -> Result<Vec<Counted>> {
	let content = RoomMessageEventContent::text_plain("unrelated");

	try_unfold((), async |()| {
		sleep(WRITE_PAUSE).await;

		if *finished.borrow() {
			return Ok(None);
		}

		let builder = PduBuilder::timeline(&content);
		let written = counted_append(&services, &room_id, &writer, builder).await?;

		Ok(Some((written, ())))
	})
	.try_collect()
	.await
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

/// Times an unrelated message from its append's return to the first sync whose
/// frontier reaches it.
///
/// A message no sync reached fails the run.
fn visible(synced: &[Synced], written: &Counted) -> Result<Duration> {
	seen_at(synced, written.count)
		.map(|seen| between(written.returned, seen))
		.ok_or_else(|| err!("No sync reached the unrelated message at {}.", written.count))
}

/// Joins each of `joiners` to the room in turn.
///
/// Each append's clock starts once the join holds the room's state lock.
#[tracing::instrument(level = "debug", skip_all)]
async fn join_each<'a, Joiners>(
	services: &Services,
	room_id: &RoomId,
	joiners: Joiners,
) -> Result<Vec<Counted>>
where
	Joiners: IntoIterator<Item = &'a OwnedUserId> + Send,
	Joiners::IntoIter: Send,
{
	joiners
		.into_iter()
		.try_stream()
		.and_then(async |joiner| {
			let member = RoomMemberEventContent::new(MembershipState::Join);
			let builder = PduBuilder::state(joiner.as_str(), &member);

			counted_append(services, room_id, joiner, builder).await
		})
		.try_collect()
		.await
}

/// Returns the hold recorded for the permit of a join's event count.
///
/// A join whose permit was not timed fails the run.
fn own_hold(own: &OwnHolds, joined: &Counted) -> Result<Duration> {
	own.get(&joined.count)
		.copied()
		.ok_or_else(|| err!("No permit was timed for the join at {}.", joined.count))
}
