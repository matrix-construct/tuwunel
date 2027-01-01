//! The runner drains each lane's records in key order, a bounded number of
//! lanes at once.
//!
//! One task owns the table of lanes, so a hint, a drain's step and a rescan
//! never race. A drain takes one record per step, seeking afresh from where the
//! last step left its lane, so no cursor is held across an effect and every
//! step sees the latest commit. A tick once a minute retries parked records and
//! rescans the map after a failed read.

use std::{
	collections::{BTreeMap, VecDeque},
	iter::{empty, from_fn, once},
	mem::{replace, take},
	pin::pin,
	sync::{Arc, atomic::Ordering},
	time::Duration,
};

use futures::{
	FutureExt, StreamExt, TryStreamExt,
	future::{
		Either::{Left, Right},
		pending, select,
	},
	stream::{FuturesUnordered, unfold},
};
use tokio::time::{Instant, sleep_until};
use tuwunel_core::{
	Result, error, implement,
	utils::{BoolExt, ReadyExt, result::NotFound},
};
use tuwunel_database::{Map, Txn};
use tuwunel_matrix::{
	Event,
	pdu::{PduEvent, RawPduId},
};

use super::{
	Effect, Lane, Service,
	key::{Key, Prefix, audience, decode, gate, lane, unpark},
	parked::due,
};
use crate::{
	rooms::search::indexed_text,
	sending::{Destination, Wakes},
};

/// Drains running at once, each on its own lane.
pub(super) const DRAINS: usize = 16;

/// Lanes waiting for a drain; a lane hinted past it is left to a rescan.
pub(super) const QUEUED: usize = 4096;

/// Recently drained lanes whose floors are kept.
const FLOORS: usize = 4096;

/// Records a drain takes in one pass before it yields.
///
/// It yields only while lanes wait for a drain, its lane then waiting behind
/// theirs, so a long backlog cannot hold a drain until it ends. With the queue
/// full, the lane is left to the next rescan, which starts it from its head.
pub(super) const PASS: usize = 64;

/// The worker ticks this often, retrying parked records and running a rescan a
/// failed read put off.
///
/// Each tick is due a whole tick after the last was taken, the first a tick
/// after the worker starts, so a stalled worker never takes a burst of them.
const TICK: Duration = Duration::from_secs(60);

/// A record a run holds.
///
/// `key` identifies the obligation in the map `held` names, and `pdu_id`
/// identifies its event.
#[derive(Clone, Copy)]
pub(super) struct Record<'a> {
	pub(super) held: Held,
	pub(super) pdu_id: &'a RawPduId,
	pub(super) key: &'a [u8],
}

/// The runner's table of lanes, owned by its loop.
///
/// Each lane is idle, waiting or draining, and each knows the key its next pass
/// starts from: its head, its floor, or a record hinted behind either. A hint
/// that arrives while a lane's step is in flight is kept until the step is
/// taken, then decides where the drain goes on.
#[derive(Default)]
pub(super) struct Table {
	/// Lanes with a step in flight.
	running: BTreeMap<Lane, Drain>,

	/// Lanes waiting for a drain, each with the key its pass starts from.
	queued: BTreeMap<Lane, Key>,

	/// The waiting lanes in arrival order.
	order: VecDeque<Lane>,

	/// Where recently drained lanes' next passes start; every record below a
	/// lane's floor was handled.
	floors: BTreeMap<Lane, Key>,

	/// Where the rescan goes on, while one runs.
	rescan: Option<Prefix>,

	/// Set by a failed read, so the next tick rescans the map.
	deferred: bool,

	/// Set while a sweep of the parked records runs, so a tick skips starting
	/// another.
	sweeping: bool,
}

/// A drain's pass over its lane.
///
/// It lives from the drain's start to its idling or its yield, so a lane that
/// yields counts its next pass afresh.
#[derive(Default)]
struct Drain {
	/// The lowest key hinted since the step in flight began.
	hinted: Option<Key>,

	/// Steps the pass has taken.
	steps: usize,
}

/// What one step of a drain found.
///
/// The key is where the lane's next pass may start: the drain goes on from a
/// handled record, and an ended lane keeps it as its floor.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
	/// The record at the key ran, was already done, had its event gone, or
	/// failed and was parked.
	Handled(Key),

	/// Nothing at or after the key runs now: the lane is empty from there, or
	/// its record there waits for its count.
	Ended(Key),

	/// Reading the lane, or the record or its event before the run's locks,
	/// failed at the key, so the pass ends there until the next tick's rescan.
	Failed(Key),
}

/// Whether a run left its record waiting.
///
/// The drain moves past a record done with, a parked one included, and ends
/// its pass at one left waiting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Run {
	/// The record is done with: run, found done or gone, or parked.
	Done,

	/// The record's gate, read under its locks, has not retired, so the record
	/// waits as it was.
	Waiting,
}

/// A run finds its record in one of two maps.
///
/// A record keeps its key in either, so the map it is held in decides which row
/// a run deletes, and whether a failure parks it or puts off its next retry.
#[derive(Clone, Copy, Debug)]
pub(super) enum Held {
	/// In its lane, outstanding.
	Outstanding,

	/// Parked after a failure, retried by the sweep.
	Parked,
}

enum Signal {
	/// A record committed under the key.
	Hint(Key),

	/// A drain took a step on its lane.
	Stepped(Lane, Outcome),

	/// The worker's minute passed.
	Tick,

	/// A sweep of the parked records finished.
	Swept,

	/// The appservice registry holds every registration.
	Loaded,
}

impl From<(Lane, Outcome)> for Signal {
	fn from((lane, outcome): (Lane, Outcome)) -> Self { Self::Stepped(lane, outcome) }
}

/// Runs every lane's records, beginning with a scan of the whole map.
///
/// It returns once the hint channel closes. Up to [`DRAINS`] drains run at
/// once, one per lane, so a lane's records run in key order, and memory is
/// bounded by the table's limits, never by the backlog. A sweep of the parked
/// records runs beside the drains, polled on the same task. Once the appservice
/// registry has loaded every registration the map is rescanned, since the
/// appservice records found before then waited without a hint to come.
#[implement(Service)]
#[tracing::instrument(name = "obligations", level = "debug", skip_all)]
pub(super) async fn run_lanes(&self) {
	let (_, receiver) = &self.hints;
	let step = |(lane, from): (Lane, Key)| Left(self.step(lane, from).map(Signal::from));
	let sweep = || Right(self.retry_parked().map(|()| Signal::Swept));
	let load_seen = self.services.appservice.ready();
	let worker = (Table::scanning(), FuturesUnordered::new(), next_tick(), load_seen);

	unfold(worker, async |(mut table, mut work, tick, load_seen)| {
		if receiver.is_closed() {
			return None;
		}

		work.extend(table.start().map(step));

		if let Some(from) = table.rescan_from() {
			table.rescanned(self.rescan_lane(&from).await);
			return Some((table.size(), (table, work, tick, load_seen)));
		}

		let signal = self
			.next_signal(&mut work, tick, load_seen)
			.await?;

		let load_seen = load_seen || matches!(signal, Signal::Loaded);
		let tick = matches!(signal, Signal::Tick)
			.then(next_tick)
			.unwrap_or(tick);

		match signal {
			| Signal::Tick => work.extend(table.ticked().then(sweep)),

			| Signal::Hint(key) => once(key)
				.chain(receiver.drain())
				.for_each(|key| table.hint(key)),

			| Signal::Loaded => table.rescan(),

			| Signal::Swept => {
				table.swept();

				#[cfg(test)]
				self.hooks.swept();
			},

			| Signal::Stepped(lane, outcome) => {
				// Hints waiting behind the step decide where its drain goes on.
				receiver.drain().for_each(|key| table.hint(key));

				let next = table.stepped(lane, outcome);

				work.extend(next.map(step));
			},
		}

		if self.rescan.swap(false, Ordering::Acquire) {
			table.rescan();
		}

		Some((table.size(), (table, work, tick, load_seen)))
	})
	.ready_for_each(|lanes| {
		self.counters
			.lanes
			.store(lanes, Ordering::Relaxed);
	})
	.await;
}

fn next_tick() -> Instant {
	Instant::now()
		.checked_add(TICK)
		.expect("a tick from now is a valid time")
}

/// Finds the next lane holding a record at or after `from`, for the rescan.
///
/// A lane whose tag this build does not know is counted as it is passed over.
/// A failed read is logged and returned, so the rescan ends and the next tick
/// runs it again, never re-reading a failing cursor in a loop.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn rescan_lane(&self, from: &[u8]) -> Result<Option<Lane>> {
	let lane = self
		.first_lane(from)
		.await
		.inspect_err(|error| error!(%error, "Rescanning obligations failed."))?;

	if lane.is_some_and(|lane| lane.effect().is_none()) {
		self.counters
			.unknown
			.fetch_add(1, Ordering::Relaxed);
	}

	Ok(lane)
}

/// Waits for the worker's tick or the registry's load, a drain's step or the
/// sweep's end, or else a hint, in that order.
///
/// The tick, due once a minute, comes first, so a busy worker still sweeps.
/// The appservice registry's load completes once, and its wait then stays
/// ready, so it is left out once it is `load_seen`. After a failed boot-time
/// load the wait goes on until a reload completes it.
///
/// Steps come before hints, so a flood of hints cannot stall the drains; the
/// worker takes the hints waiting behind a step before the step itself, so no
/// hint waits longer than one step. `None` once the channel closes.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn next_signal<Work>(
	&self,
	work: &mut FuturesUnordered<Work>,
	tick: Instant,
	load_seen: bool,
) -> Option<Signal>
where
	Work: Future<Output = Signal>,
{
	let (_, receiver) = &self.hints;
	let tick = pin!(self.tick(tick));
	let load = if load_seen {
		Right(pending())
	} else {
		Left(self.services.appservice.completed())
	};

	let load = pin!(load);
	let timed = select(tick, load).map(|timed| match timed {
		| Left(_) => Signal::Tick,
		| Right(_) => Signal::Loaded,
	});

	let hint = receiver
		.recv_async()
		.map(|hint| hint.ok().map(Signal::Hint));

	let next = if work.is_empty() {
		Left(hint)
	} else {
		Right(select(work.next(), hint).map(|next| next.factor_first().0))
	};

	match select(timed, next).await {
		| Left((signal, _)) => Some(signal),
		| Right((next, _)) => next,
	}
}

/// Waits until the worker's tick is due.
///
/// A test may give it sooner through a hook, which keeps a tick given early, so
/// the worker's next wait ends at once.
#[implement(Service)]
async fn tick(&self, due: Instant) {
	#[cfg(not(test))]
	sleep_until(due).await;

	#[cfg(test)]
	select(pin!(sleep_until(due)), pin!(self.hooks.given_tick())).await;
}

/// Creates a table that begins with a scan of the whole map, as at startup.
#[implement(Table)]
pub(super) fn scanning() -> Self {
	Self {
		rescan: Some(Lane::default().prefix()),
		..Self::default()
	}
}

/// Moves waiting lanes into free drains, yielding each with the key its pass
/// starts from.
///
/// Each lane moves as it is yielded, so a lane the caller does not take stays
/// waiting.
#[implement(Table)]
pub(super) fn start(&mut self) -> impl Iterator<Item = (Lane, Key)> + '_ {
	from_fn(move || {
		if self.running.len() >= DRAINS {
			return None;
		}

		let lane = self.order.pop_front()?;
		let from = self
			.queued
			.remove(&lane)
			.expect("a waiting lane has its start");

		self.running.insert(lane, Drain::default());

		Some((lane, from))
	})
}

/// Returns where the rescan goes on, while one runs and few lanes wait.
///
/// It stops while a drain's worth of lanes waits, so drains and hints are
/// taken between its seeks.
#[implement(Table)]
#[inline]
pub(super) fn rescan_from(&self) -> Option<Prefix> {
	self.rescan.filter(|_| self.order.len() < DRAINS)
}

/// Takes the next lane the rescan found, its end, or its failed read.
///
/// The lane's next pass starts at its head, since the hint the rescan stands
/// in for may lie anywhere in it. A failed read ends the rescan and puts
/// another off to the next tick.
#[implement(Table)]
pub(super) fn rescanned(&mut self, found: Result<Option<Lane>>) {
	let Some(lane) = found.ok() else {
		self.rescan = None;
		self.deferred = true;
		return;
	};

	self.rescan = lane.as_ref().and_then(Lane::successor);

	if let Some(lane) = lane {
		self.hint(lane.head());
	}
}

/// Takes a hint of a committed record, so its lane's next pass starts no later
/// than the record.
///
/// A drain with a step in flight goes on from the record if it sorts first; a
/// waiting lane starts no later than it; an idle lane starts at the lower of
/// its floor and the record, or at its head when it has no floor. A lane this
/// build cannot run is passed over.
#[implement(Table)]
pub(super) fn hint(&mut self, key: Key) {
	let lane = lane(&key);

	if lane.effect().is_none() {
		return;
	}

	if let Some(drain) = self.running.get_mut(&lane) {
		drain.hinted = Some(earlier(drain.hinted.take(), key));
		return;
	}

	if let Some(from) = self.queued.get_mut(&lane) {
		lower(from, key);
		return;
	}

	let from = self
		.floors
		.remove(&lane)
		.map_or_else(|| lane.head(), |floor| floor.min(key));

	self.enqueue(lane, from);
}

/// Queues a lane to start from `from`, or asks for a rescan, which finds the
/// lane again, when the queue is full.
#[implement(Table)]
fn enqueue(&mut self, lane: Lane, from: Key) {
	if self.order.len() >= QUEUED {
		self.rescan();
		return;
	}

	self.queued.insert(lane, from);
	self.order.push_back(lane);
}

/// Takes a drain's step, returning where the drain goes on, if it does.
///
/// A handled record lets the drain go on from it, or from a record hinted
/// meanwhile that sorts first. An end lets it go on only when a record was
/// hinted meanwhile, from the earlier of that record and the end; otherwise the
/// lane idles with its floor at the end. A failed read idles the lane whatever
/// was hinted, leaving it to the next tick's rescan, so a failing read is never
/// retried at once. A drain whose pass has taken [`PASS`] steps while other
/// lanes wait goes on later, its lane waiting behind theirs.
#[implement(Table)]
pub(super) fn stepped(&mut self, lane: Lane, outcome: Outcome) -> Option<(Lane, Key)> {
	let (hinted, steps) = self
		.running
		.get_mut(&lane)
		.map(Drain::taken)
		.unwrap_or_default();

	let floor = match (outcome, hinted) {
		| (Outcome::Handled(key), hinted) | (Outcome::Ended(key), hinted @ Some(_)) =>
			return self.go_on(lane, earlier(hinted, key), steps),

		| (Outcome::Ended(floor), None) => floor,

		| (Outcome::Failed(floor), _) => {
			self.deferred = true;
			floor
		},
	};

	self.running.remove(&lane);
	self.idle(lane, floor);
	None
}

#[implement(Drain)]
fn taken(&mut self) -> (Option<Key>, usize) {
	self.steps = self.steps.saturating_add(1);

	(self.hinted.take(), self.steps)
}

#[implement(Table)]
fn go_on(&mut self, lane: Lane, from: Key, steps: usize) -> Option<(Lane, Key)> {
	if steps < PASS || self.order.is_empty() {
		return Some((lane, from));
	}

	self.running.remove(&lane);
	self.enqueue(lane, from);
	None
}

/// Keeps an idle lane's floor; past [`FLOORS`] lanes every floor is dropped,
/// and those lanes' next passes start at their heads.
#[implement(Table)]
fn idle(&mut self, lane: Lane, floor: Key) {
	if self.floors.len() >= FLOORS {
		self.floors.clear();
	}

	self.floors.insert(lane, floor);
}

/// Takes the worker's tick, returning whether a sweep of the parked records
/// starts.
///
/// A rescan a failed read put off starts now, and a sweep starts unless the
/// last one still runs.
#[implement(Table)]
pub(super) fn ticked(&mut self) -> bool {
	if take(&mut self.deferred) {
		self.rescan();
	}

	!replace(&mut self.sweeping, true)
}

/// Asks for a rescan from the map's head, as some hint was lost.
#[implement(Table)]
pub(super) fn rescan(&mut self) { self.rescan = Some(Lane::default().prefix()); }

#[implement(Table)]
#[inline]
pub(super) fn swept(&mut self) { self.sweeping = false; }

/// Counts the lanes the table holds.
///
/// A lane is held while it drains, while it waits, and while it keeps a floor.
#[implement(Table)]
pub(super) fn size(&self) -> usize {
	self.running
		.len()
		.saturating_add(self.queued.len())
		.saturating_add(self.floors.len())
}

fn earlier(hinted: Option<Key>, key: Key) -> Key {
	match hinted {
		| Some(hinted) if hinted < key => hinted,
		| _ => key,
	}
}

fn lower(slot: &mut Key, key: Key) {
	if key < *slot {
		*slot = key;
	}
}

/// Takes one step of a lane's drain: its first record at or after `from`.
///
/// The outcome carries a key whether the step ran a record or ended, so the
/// table always knows where the lane's next pass may start.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self, from))]
pub(super) async fn step(&self, lane: Lane, from: Key) -> (Lane, Outcome) {
	let outcome = match self.next_record(lane, &from).await {
		| Ok(None) => Outcome::Ended(from),
		| Ok(Some(key)) => self.run_record(key).await,
		| Err(error) => {
			error!(?lane, %error, "Reading an obligation lane failed.");
			Outcome::Failed(from)
		},
	};

	(lane, outcome)
}

/// Finds the key of the lane's first record at or after `from`.
///
/// The seek reads one key: one in the next lane means this lane has none left.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn next_record(&self, lane: Lane, from: &[u8]) -> Result<Option<Key>> {
	#[cfg(test)]
	self.hooks.read()?;

	let prefix = lane.prefix();
	let keys = self
		.db
		.roomeffectpdu_obligation
		.raw_keys_from(from);

	#[cfg(test)]
	let keys = keys.inspect_ok(|_| self.hooks.visit());

	let keys = keys.map_ok(|key| {
		key.starts_with(&prefix)
			.then(|| key.iter().copied().collect())
	});

	pin!(keys).try_next().await.map(Option::flatten)
}

/// Runs the outstanding record at `key` once the count gating it has retired.
///
/// A record whose count has not retired ends its lane's pass, holding
/// nothing; the producer hints it again once the count retires. An adoption's
/// count, read from its value under its locks, ends the pass the same way. One
/// whose effect is not ready ends it the same way; a successful registry load
/// starts the rescan that finds it again. One of a tag this build cannot run
/// ends it too, though no such lane is started. A run failing under its
/// event's lock parks the record and lets the lane go on; a read failing
/// before that lock ends the pass at the record.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn run_record(&self, key: Key) -> Outcome {
	let (lane, pdu_id) = decode(&key);
	let Some(effect) = self.runnable(lane, &pdu_id) else {
		return Outcome::Ended(key);
	};

	match self
		.try_run(Held::Outstanding, effect, &pdu_id, &key)
		.await
	{
		| Ok(Run::Done) => Outcome::Handled(key),
		| Ok(Run::Waiting) => Outcome::Ended(key),
		| Err(error) => {
			error!(?lane, ?pdu_id, %error, "Reading an obligation failed.");
			Outcome::Failed(key)
		},
	}
}

/// Returns the lane's effect when this build knows its tag and the record may
/// run now.
///
/// The effect must be [`ready`](Service::ready). Every effect's gate but an
/// adoption's is its event's own count, which must have retired. An adoption's
/// lies in its record's value, which its run reads under its locks and tests
/// there.
#[implement(Service)]
pub(super) fn runnable(&self, lane: Lane, pdu_id: &RawPduId) -> Option<Effect> {
	let effect = lane
		.effect()
		.filter(|&effect| self.ready(effect))?;

	let gate = match effect {
		| Effect::AdoptReplies => return Some(effect),
		| Effect::Search | Effect::Federation | Effect::Appservice | Effect::Probe =>
			gate(pdu_id),
	};

	self.services
		.globals
		.count_retired(gate)
		.then_some(effect)
}

/// Tests whether an effect's records can run yet.
///
/// An appservice handoff waits until the registry has loaded every
/// registration; its records wait outstanding or parked, holding nothing.
/// Readiness, once come, stays.
#[implement(Service)]
pub(super) fn ready(&self, effect: Effect) -> bool {
	match effect {
		| Effect::Appservice => self.services.appservice.ready(),
		| Effect::Search | Effect::Federation | Effect::AdoptReplies | Effect::Probe => true,
	}
}

/// Runs a record's effect under its events' locks, committing the effect's
/// results with the record's delete.
///
/// The event is read once to learn the locks, then the record is read again
/// under them: a record gone by then was done, a parked one rewritten since it
/// was found due waits for its new time, and one whose event is gone is
/// deleted. A failed read of the event or the record is returned. Once the
/// record's value is read, a failed attempt parks the record, or puts off a
/// parked one's retry, under the same locks. Only an adoption whose gate has
/// yet to retire returns `Waiting`.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self, key))]
pub(super) async fn try_run(
	&self,
	held: Held,
	effect: Effect,
	pdu_id: &RawPduId,
	key: &[u8],
) -> Result<Run> {
	let records = self.records(held);
	let Some(pdu) = self.event(pdu_id).await? else {
		self.gone(records, key);
		return Ok(Run::Done);
	};

	#[cfg(test)]
	self.hooks.park().await;

	let _locks = self.lock(effect, &pdu).await;
	let Some(value) = records
		.get(key)
		.await
		.present()?
		.filter(|value| due(held, value))
	else {
		return Ok(Run::Done);
	};

	let record = Record { held, pdu_id, key };
	let run = self
		.attempt(effect, record, own_value(held, &value))
		.await
		.unwrap_or_else(|error| {
			self.park(held, key, &value, &error);
			Run::Done
		});

	Ok(run)
}

#[implement(Service)]
#[inline]
pub(super) fn records(&self, held: Held) -> &Arc<Map> {
	match held {
		| Held::Outstanding => &self.db.roomeffectpdu_obligation,
		| Held::Parked => &self.db.roomeffectpdu_parked,
	}
}

/// Deletes a record whose event is gone, purged or with its room.
#[implement(Service)]
pub(super) fn gone(&self, records: &Map, key: &[u8]) {
	records.remove(key);
	self.counters.gone.fetch_add(1, Ordering::Relaxed);
}

/// The record's own value, behind a parked record's head.
///
/// Parking puts the retry's due time and attempt count ahead of the value,
/// which no effect reads.
pub(super) fn own_value(held: Held, value: &[u8]) -> &[u8] {
	match held {
		| Held::Outstanding => value,
		| Held::Parked => unpark(value).2,
	}
}

/// Runs a record's effect on its event's row as read under its locks,
/// committing the effect's results with the record's delete.
///
/// Every read the effect needs comes first, so one that fails stages nothing.
/// The commit is flushed whatever corks are held, and only then are a
/// handoff's senders woken. A sender may still claim a handoff's rows between
/// their write and that flush, so the handoff flushes first as well, making the
/// event and the record durable before any row is visible. A crash before the
/// second flush runs the record again on restart: peers drop the event sent
/// twice by its ID, while an appservice may take it twice, under two
/// transaction IDs.
///
/// An appservice handoff reads its registrations and commits under the
/// registry's read guard, held until the commit is flushed, since an
/// unregister deletes the appservice's rows under the write guard. An adoption
/// whose gate has not retired writes nothing and waits.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn attempt(
	&self,
	effect: Effect,
	record: Record<'_>,
	value: &[u8],
) -> Result<Run> {
	let Some(pdu) = self.event(record.pdu_id).await? else {
		self.gone(self.records(record.held), record.key);
		return Ok(Run::Done);
	};

	#[cfg(test)]
	self.hooks.fail()?;

	let registry = matches!(effect, Effect::Appservice)
		.then_async(|| self.services.appservice.read())
		.await;

	let (txn, wakes) = match effect {
		| Effect::Search | Effect::Probe => self.transition(effect, &pdu, empty(), record),

		| Effect::Federation => {
			let (audience, _version) = audience(value);
			let servers = self.recipients(&pdu, audience).await?;
			let dests = servers.into_iter().map(Destination::Federation);

			self.transition(effect, &pdu, dests, record)
		},
		| Effect::Appservice => {
			let registrations = registry
				.as_deref()
				.expect("an appservice run holds the registry's guard");

			let ids = self
				.interested(registrations, &pdu, value)
				.await?;

			let dests = ids
				.into_iter()
				.map(str::to_owned)
				.map(Destination::Appservice);

			self.transition(effect, &pdu, dests, record)
		},
		| Effect::AdoptReplies => {
			let Some(txn) = self
				.adopt(&pdu, record, value)
				.boxed() // cold arm
				.await?
			else {
				return Ok(Run::Waiting);
			};

			(txn, Wakes::default())
		},
	};

	#[cfg(test)]
	self.hooks
		.before_commit(&self.services.db.engine)
		.await;

	// A sender may claim a queue row from its write on, so the event is durable first.
	if !wakes.is_empty() {
		self.flush();
	}

	txn.try_write().expect("database write error");

	#[cfg(test)]
	self.hooks.written();

	self.flush();
	drop(registry);
	self.services.sending.wake(wakes);
	self.counters.runs.fetch_add(1, Ordering::Relaxed);

	#[cfg(test)]
	self.hooks.committed(*record.pdu_id);

	Ok(Run::Done)
}

#[implement(Service)]
fn flush(&self) {
	self.services
		.db
		.engine
		.flush()
		.expect("database flush error");
}

/// Builds a record's transition: its effect's results and its delete, one
/// batch, with the sender wakes its commit owes.
///
/// A search stages the event's words as its row now reads, so none once a
/// redaction has rewritten it. A federation or appservice handoff stages a
/// queue row for each of `recipients`, which the caller resolved before
/// staging, so a failed lookup leaves no partial handoff. The probe asks for
/// nothing, so its batch holds the delete alone, as an adoption's does until
/// [`adoption_txn`](Service::adoption_txn) adds the root's summary.
#[implement(Service)]
pub(super) fn transition(
	&self,
	effect: Effect,
	pdu: &PduEvent,
	recipients: impl IntoIterator<Item = Destination>,
	record: Record<'_>,
) -> (Txn, Wakes) {
	let mut txn = self.services.db.txn();
	let wakes = match effect {
		| Effect::AdoptReplies | Effect::Probe => Wakes::default(),
		| Effect::Federation | Effect::Appservice =>
			self.services
				.sending
				.stage_pdu(&mut txn, recipients, record.pdu_id),
		| Effect::Search => {
			if let Some(text) = indexed_text(pdu.kind(), pdu.content()) {
				self.services
					.search
					.stage_index(&mut txn, record.pdu_id, &text);
			}

			Wakes::default()
		},
	};

	txn.del_raw(self.records(record.held), record.key);
	(txn, wakes)
}
