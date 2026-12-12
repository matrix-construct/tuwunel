//! Times what runs beside a workload's load: client requests, delivery sinks
//! and effect checks, each from outside the server.

use std::{
	collections::{HashMap, HashSet},
	future::ready,
	panic::resume_unwind,
	pin::pin,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};

use futures::{
	FutureExt, Stream, StreamExt, TryStreamExt,
	stream::{try_unfold, unfold},
};
use serde_json::{Value, json};
use tokio::{
	net::TcpListener,
	runtime::Handle,
	sync::{
		mpsc::{UnboundedReceiver, unbounded_channel},
		watch::Receiver,
	},
	task::JoinSet,
	time::{sleep, timeout},
};
use tuwunel_core::{
	Err, Result, err, implement,
	itertools::Itertools,
	ruma::{EventId, OwnedEventId, RoomId, api::client::search::search_events::v3::Criteria},
	utils::stream::{IterStream, TryBroadbandExt, TryReadyExt},
};
use tuwunel_database::Map;
use tuwunel_matrix::Event;
use tuwunel_service::{Services, rooms::search::RoomQuery};

use crate::{
	client::Client,
	measure::{Tombstones, between, obligation_records, tombstones},
	stub::serve as serve_stub,
};

/// How often an effect observer looks again for an effect not yet there.
const POLL: Duration = Duration::from_micros(200);

/// How often a sink is counted while its deliveries drain.
const SETTLE_POLL: Duration = Duration::from_millis(10);

/// How long an observer waits for one thing before failing the run.
const DEADLINE: Duration = Duration::from_mins(2);

/// Receipts pause this long between posts, so the poster does not saturate
/// the room.
const RECEIPT_PAUSE: Duration = Duration::from_millis(10);

/// Delivered event ids accumulate here with their arrival times, in arrival
/// order.
type Arrivals = Arc<Mutex<Vec<(Instant, OwnedEventId)>>>;

/// A sink settles on the arrivals of these events, borrowed from the workload's
/// own record of what it sent.
pub(crate) type EventIds<'a> = HashSet<&'a EventId>;

/// Each settled event maps to the arrival of its last expected copy.
pub(crate) type Completions<'a> = HashMap<&'a EventId, Instant>;

/// A tally maps each sent event to its arrivals so far and the latest of them.
type Tally<'a> = HashMap<&'a EventId, (usize, Instant)>;

/// The obligation backlog a load left, on a server that keeps one.
///
/// Both fields are present when the server keeps the record map, and both absent
/// when it does not.
pub(crate) struct Backlog {
	/// The record map's tombstones as the load ended, read before the first
	/// poll, whose scans can flush the map.
	pub(crate) load_end: Option<Tombstones>,

	/// When a poll first observed the record map empty.
	pub(crate) drained: Option<Instant>,
}

/// One incremental `/sync` response: how long its request took, the frontier
/// its `next_batch` token names, and when it arrived.
///
/// Arrival is taken once the response's body is read, before its token is
/// parsed.
pub(crate) struct Synced {
	pub(crate) latency: Duration,

	/// The stream count reached by this response's `next_batch` token.
	pub(crate) frontier: u64,

	pub(crate) arrived: Instant,

	/// Whether the watched room's timeline in this response was limited, so
	/// some of its new events reached the frontier but not the body.
	pub(crate) limited: bool,
}

/// A loopback HTTP endpoint records which events were delivered to it, and
/// when.
pub(crate) struct Sink {
	/// The endpoint's base URL.
	pub(crate) url: String,

	arrivals: Arrivals,

	/// The server loop and the recorder; dropping the sink aborts both.
	tasks: JoinSet<Result>,
}

/// Takes the `since` token for a client's first incremental `/sync`.
///
/// A workload takes it before its clock starts, so every sync in the window is
/// timed.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn opening_since(client: &Client<'_>) -> Result<String> {
	client
		.get("sync?timeout=0")
		.map(|opening| opening.and_then(next_batch))
		.await
}

/// Times incremental `/sync` requests from `since`, back to back, until
/// `finished` turns true.
///
/// A run that ends before one is timed fails rather than report no latency.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn sync_latencies(
	client: &Client<'_>,
	since: String,
	finished: &Receiver<bool>,
) -> Result<Vec<Duration>> {
	try_unfold(since, async |since| {
		if *finished.borrow() {
			return Ok(None);
		}

		let (response, latency, _) = sync_once(client, &since).await?;

		Ok(Some((latency, next_batch(response)?)))
	})
	.try_collect()
	.map(|latencies| latencies.and_then(sampled))
	.await
}

/// Times incremental `/sync` requests from `since`, back to back, until one's
/// frontier reaches the count `last` comes to name.
///
/// An event is visible to the client from the first response whose frontier
/// reaches its count, however many events a timeline's limit left out of the
/// responses; each response records whether `room_id`'s timeline was limited.
/// A token that is not a count fails the run, as does a frontier still short
/// after `DEADLINE`.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn sync_frontiers(
	client: &Client<'_>,
	since: String,
	room_id: &RoomId,
	last: &Receiver<Option<u64>>,
) -> Result<Vec<Synced>> {
	let syncs = try_unfold((since, false), async |(since, reached)| {
		if reached {
			return Ok(None);
		}

		let (response, latency, arrived) = sync_once(client, &since).await?;
		let limited = timeline_limited(&response, room_id);
		let since = next_batch(response)?;
		let frontier = since.parse()?;
		let reached = last.borrow().is_some_and(|last| frontier >= last);
		let synced = Synced { latency, frontier, arrived, limited };

		Ok(Some((synced, (since, reached))))
	})
	.try_collect();

	timeout(DEADLINE, syncs)
		.await
		.map_err(|_| err!("The sync frontier never reached the last count."))?
}

/// Sends one incremental `/sync` from `since`, and returns the response, how
/// long the request took and when the response arrived.
///
/// The clock covers building the request's path, as the judged `/sync` latency
/// has always been timed, so the figures stay comparable across sittings; the
/// caller reads the response after it stops.
async fn sync_once(client: &Client<'_>, since: &str) -> Result<(Value, Duration, Instant)> {
	let sent = Instant::now();
	let response = client
		.get(&format!("sync?timeout=0&since={since}"))
		.await?;

	let arrived = Instant::now();

	Ok((response, between(sent, arrived), arrived))
}

/// Reports whether `response` left some of `room_id`'s new events out of the
/// room's timeline.
fn timeline_limited(response: &Value, room_id: &RoomId) -> bool {
	response["rooms"]["join"][room_id.as_str()]["timeline"]["limited"]
		.as_bool()
		.unwrap_or(false)
}

/// Returns when the first of `synced` whose frontier reaches `count` arrived.
///
/// `synced` must be ordered by nondecreasing frontier, as one client's
/// back-to-back responses are.
pub(crate) fn seen_at(synced: &[Synced], count: u64) -> Option<Instant> {
	let first = synced.partition_point(|synced| synced.frontier < count);

	synced.get(first).map(|synced| synced.arrived)
}

/// Times `m.read` receipts for the room's latest event, until `finished` turns
/// true.
///
/// Each sample covers one request; the pause before it is not counted. A run
/// that ends before one is timed fails rather than report no latency.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn receipt_latencies(
	client: &Client<'_>,
	room_id: &RoomId,
	latest: &Receiver<OwnedEventId>,
	finished: &Receiver<bool>,
) -> Result<Vec<Duration>> {
	try_unfold((), async |()| {
		if *finished.borrow() {
			return Ok(None);
		}

		sleep(RECEIPT_PAUSE).await;

		let started = Instant::now();
		let path = format!("rooms/{room_id}/receipt/m.read/{}", *latest.borrow());

		client.post(&path, &json!({})).await?;

		Ok(Some((started.elapsed(), ())))
	})
	.try_collect()
	.map(|latencies| latencies.and_then(sampled))
	.await
}

/// Fails an observer that timed no request, whose percentiles would read as
/// zeros.
fn sampled(latencies: Vec<Duration>) -> Result<Vec<Duration>> {
	if latencies.is_empty() {
		return Err!("An observer timed no request before the load finished.");
	}

	Ok(latencies)
}

/// Returns when each item's effect was first seen, oldest first.
///
/// One item is checked at a time, every `POLL`, so an effect that completes
/// out of order is seen when the items before it are. An effect still absent
/// after `DEADLINE` fails the run, as does a check that fails.
// AsyncFn cannot express a Send bound on its call future without an unstable
// associated type, and every caller drives this on the bench's own task.
#[expect(clippy::future_not_send)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn completions<Items, Item, Check>(
	items: Items,
	check: Check,
) -> Result<Vec<(Item, Instant)>>
where
	Items: Stream<Item = Item>,
	Check: AsyncFn(&Item) -> Result<bool>,
{
	items
		.then(async |item| {
			let seen = timeout(DEADLINE, first_seen(&item, &check))
				.await
				.map_err(|_| err!("An effect never completed."))??;

			Ok((item, seen))
		})
		.try_collect()
		.await
}

/// Waits for the obligation backlog once a load ends, if the load succeeded.
///
/// A failed load returns its error at once, without waiting.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn drain_after<Loaded>(
	services: &Services,
	loaded: Result<Loaded>,
) -> Result<(Loaded, Backlog)> {
	let loaded = loaded?;
	let backlog = observe_backlog(services).await?;

	Ok((loaded, backlog))
}

/// Reads the record map's tombstones, then looks every `POLL` for the map to
/// hold no record, returning when a poll first observed it empty.
///
/// A server without obligations returns an empty backlog at once. A record
/// still there after `DEADLINE` fails the run, as does a failed read.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn observe_backlog(services: &Services) -> Result<Backlog> {
	let Some(records) = obligation_records(services)? else {
		return Ok(Backlog { load_end: None, drained: None });
	};

	let load_end = tombstones(records)?;
	let drained = timeout(DEADLINE, first_seen(records, &is_empty))
		.await
		.map_err(|_| err!("The obligation backlog never drained."))??;

	Ok(Backlog {
		load_end: Some(load_end),
		drained: Some(drained),
	})
}

/// Checks `item` every `POLL` until `check` holds, returning when it did.
#[expect(clippy::future_not_send)]
async fn first_seen<Item, Check>(item: &Item, check: &Check) -> Result<Instant>
where
	Check: AsyncFn(&Item) -> Result<bool>,
{
	while !check(item).await? {
		sleep(POLL).await;
	}

	Ok(Instant::now())
}

/// Reports whether `map` holds no key.
#[tracing::instrument(level = "trace", skip_all)]
async fn is_empty(map: &Arc<Map>) -> Result<bool> {
	let keys = map.raw_keys();

	pin!(keys)
		.try_next()
		.map(|next| next.map(|key| key.is_none()))
		.await
}

/// Reports whether the room's search finds an event matching `criteria`.
///
/// No hit yet lets an observer look again; a failed search fails its check.
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn searchable(
	services: &Services,
	room_id: &RoomId,
	criteria: &Criteria,
) -> Result<bool> {
	let query = RoomQuery {
		room_id,
		requester: None,
		criteria,
		limit: 1,
		before: None,
	};

	let hits = services.search.search_pdu_ids(&query).await?;

	Ok(pin!(hits).next().map(|hit| hit.is_some()).await)
}

/// Reports whether each of `targets` is stored redacted.
///
/// A failed read fails the check.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn redacted<'a, Targets>(services: &Services, targets: Targets) -> Result<bool>
where
	Targets: Iterator<Item = &'a EventId> + Send,
{
	targets
		.try_stream()
		.broad_and_then(|target| services.timeline.get_pdu(target))
		.try_all(|pdu| ready(pdu.is_redacted()))
		.await
}

/// Serves a sink on a loopback port.
///
/// The sink owns the tasks serving and recording it.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn serve_sink(services: &Services) -> Result<Sink> {
	let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
	let url = format!("http://{}", listener.local_addr()?);
	let (sent, received) = unbounded_channel();
	let arrivals = Arrivals::default();
	let tasks = sink_tasks(
		services.server.runtime(),
		serve_stub(listener, sent).map(Ok),
		record(received, arrivals.clone()),
	);

	Ok(Sink { url, arrivals, tasks })
}

fn sink_tasks<Serve, Record>(runtime: &Handle, serve: Serve, record: Record) -> JoinSet<Result>
where
	Serve: Future<Output = Result> + Send + 'static,
	Record: Future<Output = Result> + Send + 'static,
{
	let mut tasks = JoinSet::new();

	tasks.spawn_on(serve, runtime);
	tasks.spawn_on(record, runtime);
	tasks
}

/// Records when each request arrived, then the events it carried.
///
/// The arrival is the instant the recorder takes the request off its queue;
/// the recorder waits on that queue, so only a backlog of requests delays it.
/// A body that is not JSON, or that names an invalid event id, stops the
/// recorder with that error.
async fn record(received: UnboundedReceiver<(String, Vec<u8>)>, arrivals: Arrivals) -> Result {
	unfold(received, async |mut received| {
		received
			.recv()
			.await
			.map(|request| (request, received))
	})
	.map(Ok)
	.ready_try_for_each(|(_, body)| {
		let arrived = Instant::now();
		let body: Value = serde_json::from_slice(&body)?;

		event_ids(&body).process_results(|delivered| {
			let delivered = delivered.map(|event_id| (arrived, event_id));

			arrivals.lock().expect("locked").extend(delivered);
		})
	})
	.await
}

/// Returns the event ids an appservice transaction or a push notification
/// carries.
///
/// A body that is neither, such as a ping, carries none.
fn event_ids(body: &Value) -> impl Iterator<Item = Result<OwnedEventId>> + '_ {
	let pushed = body["notification"]["event_id"].as_str();
	let transacted = body["events"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|event| event["event_id"].as_str());

	pushed
		.into_iter()
		.chain(transacted)
		.map(|event_id| EventId::parse(event_id).map_err(Into::into))
}

/// Takes the `since` token for the next request out of a sync response.
fn next_batch(mut response: Value) -> Result<String> {
	match response["next_batch"].take() {
		| Value::String(since) => Ok(since),
		| _ => Err!("A sync response lacks a next_batch token."),
	}
}

/// Waits until each of `sent`'s events has arrived `copies` times or more, and
/// returns the latest arrival seen for each.
///
/// Arrivals of other events, such as the fixture's, are left out. Falling short
/// after `DEADLINE` fails the run, as does the sink's server or recorder
/// stopping; a panic in either is raised again here.
#[implement(Sink)]
pub(crate) async fn settle<'a>(
	self,
	sent: &EventIds<'a>,
	copies: usize,
) -> Result<Completions<'a>> {
	let Self { arrivals, tasks, .. } = self;

	timeout(DEADLINE, deliveries(&arrivals, tasks, sent, copies))
		.await
		.map_err(|_| err!("Deliveries to a sink fell short of {copies} per event."))?
}

/// Polls `arrivals` every `SETTLE_POLL` until `sent`'s events have their
/// copies, failing as soon as either task stops.
async fn deliveries<'a>(
	arrivals: &Arrivals,
	mut tasks: JoinSet<Result>,
	sent: &EventIds<'a>,
	copies: usize,
) -> Result<Completions<'a>> {
	loop {
		check_tasks(&mut tasks)?;

		let tally = tally(&arrivals.lock().expect("locked"), sent);

		if let Some(completions) = settled(tally, sent.len(), copies) {
			return Ok(completions);
		}

		sleep(SETTLE_POLL).await;
	}
}

fn check_tasks(tasks: &mut JoinSet<Result>) -> Result {
	match tasks.try_join_next() {
		| None => Ok(()),
		| Some(Err(error)) if error.is_panic() => resume_unwind(error.into_panic()),
		| Some(Ok(Err(error))) => Err(error),
		| Some(_) => Err!("A sink's server or recorder stopped."),
	}
}

/// Counts the arrivals of `sent`'s events, keeping the latest of each.
fn tally<'a>(arrivals: &[(Instant, OwnedEventId)], sent: &EventIds<'a>) -> Tally<'a> {
	arrivals
		.iter()
		.filter_map(|(arrived, event_id)| {
			let event_id: &EventId = event_id;
			let event_id = sent.get(event_id)?;

			Some((*event_id, *arrived))
		})
		.into_grouping_map()
		.fold_with(
			|_, &arrived| (0, arrived),
			|(count, last): (usize, Instant), _, arrived| {
				(count.saturating_add(1), last.max(arrived))
			},
		)
}

/// Returns each event's latest arrival once all `expected` events have
/// arrived `copies` times or more.
fn settled(tally: Tally<'_>, expected: usize, copies: usize) -> Option<Completions<'_>> {
	let settled = tally.len() == expected && tally.values().all(|&(count, _)| count >= copies);

	settled.then(|| {
		tally
			.into_iter()
			.map(|(event_id, (_, last))| (event_id, last))
			.collect()
	})
}
