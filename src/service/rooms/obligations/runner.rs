//! The runner drains each lane's records in key order, a bounded number of
//! lanes at once.
//!
//! One task owns the table of lanes, so a hint, a drain's step and a rescan
//! never race. A drain takes one record per step, seeking afresh from where the
//! last step left its lane, so no cursor is held across an effect and every
//! step sees the latest commit.

use std::{
	collections::{BTreeMap, VecDeque},
	future::ready,
	iter::{from_fn, once},
	pin::pin,
	sync::atomic::Ordering,
};

use futures::{
	StreamExt, TryStreamExt,
	future::{
		Either::{Left, Right},
		select,
	},
	stream::{FuturesUnordered, unfold},
};
use loole::Receiver;
use ruma::OwnedEventId;
use tuwunel_core::{
	Result, error, implement,
	smallvec::SmallVec,
	utils::{mutex_map::Guard, result::NotFound},
	warn,
};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	Event,
	pdu::{PduEvent, RawPduId},
};

use super::{
	Effect, Lane, Service,
	key::{Key, Prefix, decode, gate, lane},
};

/// Drains running at once, each on its own lane.
pub(super) const DRAINS: usize = 16;

/// Lanes waiting for a drain; a lane hinted past it is left to a rescan.
pub(super) const QUEUED: usize = 4096;

/// Recently drained lanes whose floors are kept.
const FLOORS: usize = 4096;

/// The locks a run holds through its commit, usually its event's alone.
type EventGuards = SmallVec<[Guard<OwnedEventId, ()>; 1]>;

/// The runner's table of lanes, owned by its loop.
///
/// Each lane is idle, waiting or draining, and each knows the key its next pass
/// starts from: its head, its floor, or a record hinted behind either. A hint
/// that arrives while a lane's step is in flight is kept until the step is
/// taken, then decides where the drain goes on.
#[derive(Default)]
pub(super) struct Table {
	/// Lanes with a step in flight, each with the lowest key hinted since.
	running: BTreeMap<Lane, Option<Key>>,

	/// Lanes waiting for a drain, each with the key its pass starts from.
	queued: BTreeMap<Lane, Key>,

	/// The waiting lanes in arrival order.
	order: VecDeque<Lane>,

	/// Where recently drained lanes' next passes start; every record below a
	/// lane's floor was handled.
	floors: BTreeMap<Lane, Key>,

	/// Where the rescan goes on, while one runs.
	rescan: Option<Prefix>,
}

/// What one step of a drain found.
///
/// The key is where the lane's next pass may start: the drain goes on from a
/// handled record, and an ended lane keeps it as its floor.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
	/// The record at the key ran, was already done, or its event was gone.
	Handled(Key),

	/// Nothing at or after the key runs now: the lane is empty from there, or
	/// its record there waits for its count or failed.
	Ended(Key),
}

enum Signal {
	/// A record committed under the key.
	Hint(Key),

	/// A drain took a step on its lane.
	Stepped(Lane, Outcome),
}

/// Runs every lane's records, beginning with a scan of the whole map.
///
/// It returns once the hint channel closes. Up to [`DRAINS`] drains run at
/// once, one per lane, so a lane's records run in key order, and memory is
/// bounded by the table's limits, never by the backlog.
#[implement(Service)]
#[tracing::instrument(name = "obligations", level = "debug", skip_all)]
pub(super) async fn run_lanes(&self) {
	let (_, receiver) = &self.hints;
	let worker = (Table::scanning(), FuturesUnordered::new());

	unfold(worker, async |(mut table, mut drains)| {
		if receiver.is_closed() {
			return None;
		}

		drains.extend(
			table
				.start()
				.map(|(lane, from)| self.step(lane, from)),
		);

		if let Some(from) = table.rescan_from() {
			table.rescanned(self.rescan_lane(&from).await);
			return Some(((), (table, drains)));
		}

		match next_signal(receiver, &mut drains).await? {
			| Signal::Hint(key) => once(key)
				.chain(receiver.drain())
				.for_each(|key| table.hint(key)),

			| Signal::Stepped(lane, outcome) => {
				// Hints waiting behind the step decide where its drain goes on.
				receiver.drain().for_each(|key| table.hint(key));

				let next = table.stepped(lane, outcome);

				drains.extend(next.map(|(lane, from)| self.step(lane, from)));
			},
		}

		if self.rescan.swap(false, Ordering::Acquire) {
			table.rescan();
		}

		Some(((), (table, drains)))
	})
	.for_each(ready)
	.await;
}

/// Finds the next lane holding a record at or after `from`, for the rescan.
///
/// A failed read is logged and ends the rescan, so a failing cursor is never
/// read again in a loop.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn rescan_lane(&self, from: &[u8]) -> Option<Lane> {
	self.first_lane(from)
		.await
		.inspect_err(|error| error!(%error, "Rescanning obligations failed."))
		.ok()
		.flatten()
}

/// Waits for a drain's step, or else for a hint.
///
/// Steps come first, so a flood of hints cannot stall the drains; the worker
/// takes the hints waiting behind a step before the step itself, so no hint
/// waits longer than one step. `None` once the channel closes.
async fn next_signal<Drain>(
	receiver: &Receiver<Key>,
	drains: &mut FuturesUnordered<Drain>,
) -> Option<Signal>
where
	Drain: Future<Output = (Lane, Outcome)>,
{
	let hint = receiver.recv_async();

	if drains.is_empty() {
		return hint.await.ok().map(Signal::Hint);
	}

	match select(drains.next(), hint).await {
		| Left((stepped, _)) => stepped.map(|(lane, outcome)| Signal::Stepped(lane, outcome)),
		| Right((hint, _)) => hint.ok().map(Signal::Hint),
	}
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

		self.running.insert(lane, None);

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

/// Takes the next lane the rescan found, or its end.
///
/// The lane's next pass starts at its head, since the hint the rescan stands
/// in for may lie anywhere in it.
#[implement(Table)]
pub(super) fn rescanned(&mut self, lane: Option<Lane>) {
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

	if let Some(hinted) = self.running.get_mut(&lane) {
		*hinted = Some(earlier(hinted.take(), key));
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
/// lane idles with its floor at the end.
#[implement(Table)]
pub(super) fn stepped(&mut self, lane: Lane, outcome: Outcome) -> Option<(Lane, Key)> {
	let hinted = self.running.get_mut(&lane).and_then(Option::take);

	match (outcome, hinted) {
		| (Outcome::Handled(key), hinted) | (Outcome::Ended(key), hinted @ Some(_)) =>
			Some((lane, earlier(hinted, key))),

		| (Outcome::Ended(floor), None) => {
			self.running.remove(&lane);
			self.idle(lane, floor);
			None
		},
	}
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

/// Asks for a rescan from the map's head, as some hint was lost.
#[implement(Table)]
pub(super) fn rescan(&mut self) { self.rescan = Some(Lane::default().prefix()); }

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
			Outcome::Ended(from)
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
	let prefix = lane.prefix();
	let keys = self
		.db
		.roomeffectpdu_obligation
		.raw_keys_from(from)
		.map_ok(|key| {
			key.starts_with(&prefix)
				.then(|| key.iter().copied().collect())
		});

	pin!(keys).try_next().await.map(Option::flatten)
}

/// Runs the record at `key` once the count gating it has retired.
///
/// A record whose count has not retired ends its lane's pass, holding
/// nothing; the producer hints it again once the count retires. One of a tag
/// this build cannot run ends it too, though no such lane is started.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn run_record(&self, key: Key) -> Outcome {
	let (lane, pdu_id) = decode(&key);
	let Some(effect) = lane
		.effect()
		.filter(|&effect| self.ready(effect, &pdu_id))
	else {
		return Outcome::Ended(key);
	};

	match self.try_run(effect, &pdu_id, &key).await {
		| Ok(()) => Outcome::Handled(key),
		| Err(error) => {
			warn!(?lane, ?pdu_id, %error, "Running an obligation failed.");
			Outcome::Ended(key)
		},
	}
}

/// Whether the count gating a record of `effect` has retired.
///
/// The probe's gate is its event's own count. An effect whose gate lies in its
/// record's value would need that value here, and the value read again under
/// its locks tested once more.
#[implement(Service)]
fn ready(&self, effect: Effect, pdu_id: &RawPduId) -> bool {
	let gate = match effect {
		| Effect::Probe => gate(pdu_id),
	};

	self.services.globals.count_retired(gate)
}

/// Runs a record's effect under its events' locks, committing the effect's
/// results with the record's delete.
///
/// The event is read once to learn the locks, then the record and the event's
/// row are read again under them: a record gone by then was done, and one
/// whose event is gone at either read is deleted. The commit is flushed
/// whatever corks are held, so it survives a crash before anything acts on it.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self, key))]
async fn try_run(&self, effect: Effect, pdu_id: &RawPduId, key: &[u8]) -> Result {
	let Some(pdu) = self.event(pdu_id).await? else {
		self.gone(key);
		return Ok(());
	};

	#[cfg(test)]
	self.hooks.park().await;

	let _events = self.lock_events(effect, &pdu).await;

	if self
		.db
		.roomeffectpdu_obligation
		.exists(key)
		.await
		.present()?
		.is_none()
	{
		return Ok(());
	}

	if self
		.services
		.timeline
		.pdu_id_exists(pdu_id)
		.await
		.present()?
		.is_none()
	{
		self.gone(key);
		return Ok(());
	}

	let txn = self.transition(key);

	#[cfg(test)]
	self.hooks.before_commit();

	txn.try_write().expect("database write error");
	self.services
		.db
		.engine
		.flush()
		.expect("database flush error");

	#[cfg(test)]
	self.hooks.committed(*pdu_id);

	Ok(())
}

/// Deletes a record whose event is gone, purged or with its room.
#[implement(Service)]
fn gone(&self, key: &[u8]) { self.db.roomeffectpdu_obligation.remove(key); }

/// Takes the evaluation locks an effect's run holds, its record's event's
/// among them.
#[implement(Service)]
async fn lock_events(&self, effect: Effect, pdu: &PduEvent) -> EventGuards {
	let mutex_event = &self.services.timeline.mutex_event;

	match effect {
		| Effect::Probe => [mutex_event.lock(pdu.event_id()).await].into(),
	}
}

/// Builds a record's transition: its effect's results and its delete, one
/// batch.
///
/// The probe asks for nothing, so its batch holds the delete alone.
#[implement(Service)]
fn transition(&self, key: &[u8]) -> Txn {
	let mut txn = self.services.db.txn();

	txn.del_raw(&self.db.roomeffectpdu_obligation, key);
	txn
}
