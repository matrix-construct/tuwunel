//! Retrieves older room history from federation and inserts validated events.
//!
//! A remote timestamp claim only prompts a request and is never the answer.
//! Backfilled events receive negative stream counts so they sort before normal
//! history.

use std::{
	cmp::Reverse,
	collections::{BTreeSet, VecDeque},
	convert::identity,
	iter::once,
	num::NonZeroUsize,
	pin::pin,
};

use futures::{FutureExt, Stream, StreamExt, TryFutureExt, future::try_join3, stream::unfold};
use ruma::{
	CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedServerName,
	RoomId, ServerName, UInt, api::Direction, events::TimelineEventType,
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Err, Error, Result, at, debug, debug_warn, implement, is_false,
	itertools::Itertools,
	smallvec::SmallVec,
	utils::{
		BoolExt, IterStream, OptionExt, ReadyExt, TryReadyExt,
		future::{BoolExt as FutureBoolExt, TryExtExt},
		result::NotFound,
	},
	validated, warn,
};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	PduEvent,
	event::Event,
	pdu::{PduCount, PduId, PrevEvents, RawPduId},
};

use super::{bias_count, redact::Redaction};
use crate::{
	federation::Candidates,
	fetcher::{Op, Opts},
	rooms::{
		event_handler::{Requested, parse_requested_pdu},
		search::stored_indexed_text,
	},
};

mod candidates;
mod policy;
mod replaced;
#[cfg(test)]
mod tests;

/// Events requested per backfill batch.
const BACKFILL_LIMIT: NonZeroUsize = NonZeroUsize::new(100).unwrap();

const BACKFILL_ATTEMPT_LIMIT: NonZeroUsize = NonZeroUsize::new(5).unwrap();

const BACKFILL_BATCH_ATTEMPTS: usize = 3;

/// What backfill did with one remotely supplied event.
///
/// A deferred event ends ingestion of its batch and the backfill call, so
/// nothing older is prepended past it; a skipped one does not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backfilled {
	/// The event joined the room's history.
	Prepended,

	/// The event was left out, as one accepted already or withheld as
	/// soft-failed.
	Skipped,

	/// The room's policy server, or an antispam receiver failing closed, gave
	/// no verdict on the event, which stays an unmarked outlier until backfill
	/// offers it again.
	Deferred,
}

/// The `event_id` and timestamp parsed back out of an [`Op::TimestampToEvent`]
/// fetch outcome.
#[derive(Deserialize)]
struct TimestampHit {
	event_id: OwnedEventId,
	origin_server_ts: MilliSecondsSinceUnixEpoch,
}

/// The fields of a backfilled event that place it in the ingestion order.
///
/// Only these two are read, so the rest of the event is skipped over.
#[derive(Deserialize)]
struct Placement {
	#[serde(rename = "type")]
	kind: TimelineEventType,

	depth: UInt,
}

/// One backfill request.
///
/// It holds where the request starts, the candidates still left for the room's
/// oldest event, the frontier seeds already asked, and the counted requests
/// left.
#[cfg_attr(test, derive(Debug, PartialEq))]
struct Attempt {
	seed: Seed,
	anchor: Candidates,
	asked: Passed,
	remaining: usize,
}

/// Where a backfill request starts.
///
/// The first move off the oldest event is the call's only uncounted request.
/// Once the call has fallen back to the oldest event, frontier seeds not yet
/// asked wait until no candidate is left for it.
#[cfg_attr(test, derive(Debug, PartialEq))]
enum Seed {
	/// The room's oldest event, before the seed walk has moved.
	Oldest,

	/// Another event the walk reached, asked of every candidate: a withheld one,
	/// or the oldest event still missing history.
	Frontier(OwnedEventId),

	/// The room's oldest event again, asked of the candidates left for it.
	Fallback,
}

type Passed = BTreeSet<OwnedEventId>;

type Pending = VecDeque<(OwnedEventId, PrevEvents)>;

type Frontier = SmallVec<[OwnedEventId; 1]>;

type Unheld = SmallVec<[OwnedEventId; 1]>;

/// The outcome of one backfill request.
///
/// From the first request `Empty` and `Prepended` can lead to another, and from
/// any later one every outcome but `Deferred` can.
enum Batch {
	/// No candidate answered.
	Unanswered,

	/// At least one event was prepended.
	Prepended,

	/// The origin answered, and nothing was prepended.
	Empty(OwnedServerName),

	/// An event was deferred, so the rest of the batch and the call wait for a
	/// later request.
	Deferred {
		/// Whether events ahead of it were prepended.
		prepended: bool,
	},
}

/// Attempts federation backfill when a request reaches local history's edge.
///
/// Backfill is skipped after the create event and for effectively empty rooms
/// that are not world-readable. The first request asks from the room's oldest
/// event. Before it, a scan finds the oldest event still missing history, which
/// lies above the first once a later batch left that one's history whole; after
/// each batch the frontier is walked from the first event and then from that
/// one, and its events are asked in turn while requests are left, every branch
/// of a withheld fork even after a prepend. A first batch that prepends nothing
/// is otherwise asked again of the remaining candidates, and a seed that cannot
/// progress returns to the oldest event first. An event the room's policy
/// server gives no verdict on ends the call, so nothing older is prepended past
/// it. No candidate, a remote fetch failure, or an empty accepted chunk is
/// treated as a successful best-effort outcome.
#[implement(super::Service)]
#[tracing::instrument(name = "backfill", level = "debug", skip(self))]
pub async fn backfill_if_required(&self, room_id: &RoomId, from: PduCount) -> Result {
	let (first_pdu_count, first_pdu) = self.first_item_in_room(room_id).await?;

	if first_pdu_count < from {
		return Ok(());
	}

	// No backfill required, reached the end.
	if *first_pdu.event_type() == TimelineEventType::RoomCreate {
		return Ok(());
	}

	let empty_room = self
		.services
		.state_cache
		.room_joined_count(room_id)
		.map_ok_or(true, |count| count <= 1);

	let not_world_readable = self
		.services
		.state_accessor
		.is_world_readable(room_id)
		.map(is_false!());

	// Room is empty (1 user or none), there is no one that can backfill
	if empty_room.and(not_world_readable).await {
		return Ok(());
	}

	let eligible = self.backfill_candidates(room_id).await;

	let no_backfill = || {
		warn!(%room_id, "No servers could backfill, but backfill was needed");
		Ok(())
	};

	// Given no candidates the fetcher picks its own, some of them servers that are
	// not in the room.
	if eligible.is_empty() {
		return no_backfill();
	}

	// The first event's own walk already covers it when the scan stops there.
	let scanned = pin!(self.backfill_edges(room_id))
		.next()
		.map(|edge| edge.filter(|edge| edge.event_id != first_pdu.event_id))
		.await;

	// The oldest event goes first: a responder holding a withheld seed only as an
	// outlier answers it with nothing.
	let first = Attempt {
		seed: Seed::Oldest,
		anchor: eligible.clone(),
		asked: Passed::new(),
		remaining: BACKFILL_BATCH_ATTEMPTS,
	};

	let attempts = unfold(Some(first), async |attempt| {
		let attempt: Attempt = attempt?;
		let (event_id, candidates) = match &attempt.seed {
			| Seed::Frontier(event_id) => (event_id.as_ref(), &eligible),
			| Seed::Oldest | Seed::Fallback => (first_pdu.event_id(), &attempt.anchor),
		};

		let batch = self
			.backfill_batch(room_id, event_id, candidates)
			.await;

		let next = match &batch {
			| Ok(batch) if walks(&attempt, batch) => {
				// Walked again after each batch, so withheld events the batch stored
				// extend the frontier.
				let frontier: Frontier = self
					.backfill_seeds(room_id, &first_pdu, scanned.as_ref())
					.collect()
					.boxed() // size firewall
					.await;

				retry(attempt, batch, first_pdu.event_id(), &frontier)
			},
			| _ => None,
		};

		Some((batch, next))
	});

	let (prepended, last) = attempts
		.ready_fold((false, None), |(prepended, _), batch| {
			let prepends =
				matches!(batch, Ok(Batch::Prepended | Batch::Deferred { prepended: true }));

			(prepended || prepends, Some(batch))
		})
		.await;

	match (prepended, last) {
		| (_, Some(Err(error))) => Err(error),
		| (true, _) => Ok(()),
		| (false, Some(Ok(Batch::Unanswered))) => no_backfill(),
		| (false, _) => {
			warn!(%room_id, "Backfill was required but prepended no events");
			Ok(())
		},
	}
}

/// Asks the candidates for the events before `seed` and ingests the batch.
///
/// A fetch no candidate answers is `Unanswered` and an unparsable response is
/// an error, while each event's own ingestion failure only leaves it out of the
/// count. Ingestion stops at the first deferred event.
#[implement(super::Service)]
#[tracing::instrument(skip(self, eligible), level = "debug")]
async fn backfill_batch(
	&self,
	room_id: &RoomId,
	seed: &EventId,
	eligible: &Candidates,
) -> Result<Batch> {
	let opts = Opts::new(Op::Backfill, room_id.to_owned())
		.event_id(seed.to_owned())
		.candidates(eligible.iter().cloned())
		.attempt_limit(BACKFILL_ATTEMPT_LIMIT)
		.backfill_limit(BACKFILL_LIMIT);

	let Ok(outcome) = self.services.fetcher.fetch(opts).await else {
		return Ok(Batch::Unanswered);
	};

	let pdus: Vec<Box<RawJsonValue>> = serde_json::from_slice(&outcome.bytes)?;
	let batch_size = pdus.len();
	let counted = self
		.backfill_pdus(room_id, &outcome.origin, pdus)
		.await;

	let prepended = counted.unwrap_or_else(identity);

	debug!(
		%room_id,
		%seed,
		origin = %outcome.origin,
		batch_size,
		prepended,
		deferred = counted.is_err(),
		"Processed backfill response",
	);

	let batch = match counted {
		| Err(_) => Batch::Deferred { prepended: prepended > 0 },
		| Ok(0) => Batch::Empty(outcome.origin.clone()),
		| Ok(_) => Batch::Prepended,
	};

	Ok(batch)
}

/// Ingests a backfill response, stopping at the first deferred event.
///
/// The events are taken in `ingestion_order`, so nothing older is prepended
/// past a deferred event, and no more of them than one request asks for.
/// Returns the number of prepended events, in `Err` when a deferred event
/// stopped ingestion and in `Ok` otherwise. A transient storage fault defers its event too; any other
/// failure only leaves the event out of the count.
#[implement(super::Service)]
#[tracing::instrument(skip(self, pdus), level = "debug")]
pub async fn backfill_pdus(
	&self,
	room_id: &RoomId,
	origin: &ServerName,
	pdus: Vec<Box<RawJsonValue>>,
) -> Result<usize, usize> {
	let room_version = self
		.services
		.event_handler
		.incoming_room_version(room_id)
		.inspect_err(|e| debug_warn!(%room_id, %e, "Cannot take history of an unknown room"))
		.await;

	let Ok(room_version) = room_version else {
		return Ok(0);
	};

	let failed = |e: Error| match e.is_transient_io() {
		| true => Backfilled::Deferred,
		| false => Backfilled::Skipped,
	};

	ingestion_order(pdus)
		.take(BACKFILL_LIMIT.get())
		.filter_map(|pdu| {
			parse_requested_pdu(room_id, &room_version, &pdu)
				.inspect_err(|e| debug_warn!(%room_id, %e, "Failed to parse backfilled pdu"))
				.ok()
		})
		.stream()
		.then(|event| {
			self.backfill_event(room_id, origin, event)
				.inspect_err(|e| debug_warn!(%room_id, %e, "Failed to add backfilled pdu"))
				.unwrap_or_else(failed)
		})
		.map(Ok)
		.ready_try_fold(0_usize, tally)
		.await
}

/// Orders a backfill response for ingestion: newest first by depth, and the
/// create event last whatever depth it claims.
///
/// An event's ancestors all have a smaller depth, so nothing ingested ahead of
/// a deferred event is among them, and the create event, whose prepend ends
/// backfill for the room, comes after every other event. An event whose type
/// or depth cannot be read goes first, for ingestion to reject.
fn ingestion_order(pdus: Vec<Box<RawJsonValue>>) -> impl Iterator<Item = Box<RawJsonValue>> {
	pdus.into_iter()
		.sorted_by_cached_key(|pdu| placement(pdu))
}

fn placement(pdu: &RawJsonValue) -> Option<(bool, Reverse<UInt>)> {
	serde_json::from_str(pdu.get())
		.ok()
		.map(|Placement { kind, depth }| (kind == TimelineEventType::RoomCreate, Reverse(depth)))
}

/// Counts a batch's prepended events, ending at the first deferred one.
///
/// The count so far comes back as the error, so nothing after a deferred event
/// is ingested.
fn tally(prepended: usize, outcome: Backfilled) -> Result<usize, usize> {
	match outcome {
		| Backfilled::Skipped => Ok(prepended),
		| Backfilled::Prepended => Ok(prepended.saturating_add(1)),
		| Backfilled::Deferred => Err(prepended),
	}
}

/// Finds the events, oldest first, below which history is still missing.
///
/// The scan rises from the room's first event in stream order and ends at the
/// create event. It passes each event whose frontier names only events already
/// in the timeline: the event backfill prepended last can be such a one, and
/// asking from it could then never fetch anything new. An unreadable event is
/// passed over.
#[implement(super::Service)]
pub fn backfill_edges<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = PduEvent> + Send + 'a {
	self.pdus(None, room_id, None)
		.ready_filter_map(move |item| {
			item.map(at!(1))
				.inspect_err(|error| debug_warn!(%room_id, %error, "Skipped an unreadable event"))
				.ok()
		})
		.ready_take_while(|pdu| *pdu.event_type() != TimelineEventType::RoomCreate)
		.filter_map(async |pdu| {
			self.misses_history(room_id, &pdu)
				.await
				.then_some(pdu)
		})
}

/// Walks the frontier from the room's first event, then from the scanned event.
///
/// The first event's seeds come first, so a scanned event only adds requests
/// behind them.
#[implement(super::Service)]
pub fn backfill_seeds<'a>(
	&'a self,
	room_id: &'a RoomId,
	first: &'a PduEvent,
	scanned: Option<&'a PduEvent>,
) -> impl Stream<Item = OwnedEventId> + Send + 'a {
	once(first)
		.chain(scanned)
		.stream()
		.flat_map(|root| self.backfill_frontier(room_id, root))
		.map(at!(0))
}

/// Whether the frontier from `pdu` names an event missing from the timeline.
///
/// A predecessor whose timeline id cannot be read counts as missing.
#[implement(super::Service)]
async fn misses_history(&self, room_id: &RoomId, pdu: &PduEvent) -> bool {
	self.backfill_frontier(room_id, pdu)
		.flat_map(|(_, unheld)| unheld.into_iter().stream())
		.any(async |prev| self.get_pdu_id(&prev).is_err().await)
		.await
}

/// Finds the events below which backfill still has history to ask for.
///
/// The walk starts at `oldest` and passes breadth first through each
/// predecessor stored as a soft-failed outlier of the room, which backfill
/// would withhold. It yields every event it reaches, `oldest` first, that names
/// a predecessor of any other kind, with those predecessors, since a request
/// from that event reaches them. An event met a second time is not walked
/// again.
#[implement(super::Service)]
pub fn backfill_frontier<'a>(
	&'a self,
	room_id: &'a RoomId,
	oldest: &'a PduEvent,
) -> impl Stream<Item = (OwnedEventId, Unheld)> + Send + 'a {
	let root = (oldest.event_id.clone(), oldest.prev_events.clone());
	let start = (Pending::from([root]), Passed::new());

	unfold(start, async |(pending, passed)| {
		let ((event_id, prev_events), pending) = pop(pending)?;
		let (pending, passed, unheld) = prev_events
			.iter()
			.stream()
			.then(async |prev| {
				let withheld = self
					.services
					.pdu_metadata
					.get_soft_failed_outlier(room_id, prev)
					.ok()
					.await;

				(prev, withheld)
			})
			.ready_fold((pending, passed, Unheld::new()), enqueue)
			.await;

		let reaches = unheld.is_empty().is_false();

		Some((reaches.then_some((event_id, unheld)), (pending, passed)))
	})
	.ready_filter_map(identity)
}

fn pop(mut pending: Pending) -> Option<((OwnedEventId, PrevEvents), Pending)> {
	let next = pending.pop_front()?;

	Some((next, pending))
}

fn enqueue(
	(mut pending, mut passed, mut unheld): (Pending, Passed, Unheld),
	(prev, withheld): (&OwnedEventId, Option<PduEvent>),
) -> (Pending, Passed, Unheld) {
	match withheld {
		| None => unheld.push(prev.clone()),
		| Some(PduEvent { event_id, prev_events, .. }) =>
			if passed.insert(event_id.clone()) {
				pending.push_back((event_id, prev_events));
			},
	}

	(pending, passed, unheld)
}

/// Whether a request can follow `batch`, so the walk is worth running.
///
/// It holds whenever `retry` can answer one: the first request leads on unless
/// no candidate answered it, and every later one is counted. A deferred event
/// ends the call.
fn walks(attempt: &Attempt, batch: &Batch) -> bool {
	match (&attempt.seed, batch) {
		| (_, Batch::Deferred { .. }) => false,
		| (Seed::Oldest, _) => !matches!(batch, Batch::Unanswered),
		| (Seed::Frontier(_) | Seed::Fallback, _) => attempt.remaining > 1,
	}
}

/// The request after one backfill request, while any are left.
///
/// `frontier` is the walk after `batch` from the oldest event and then from the
/// call's scanned event. An answered first request is followed by the first
/// other frontier event; after a prepend the oldest event is not asked again. A
/// seed that progressed is followed by the next frontier event not yet asked,
/// so a prepend does not end the call while a branch of a withheld fork is left
/// and the budget allows another request; one that made no progress hands the
/// call to the oldest event's remaining candidates first. Once the seeds are
/// spent, the oldest event is asked again of those candidates if it is itself
/// on the frontier. The request the walk first moves after is not counted, so a
/// walk resumed over stored withheld events keeps the whole budget. A deferred
/// event ends the call, so no other origin or seed is asked past it.
fn retry(
	attempt: Attempt,
	batch: &Batch,
	oldest: &EventId,
	frontier: &[OwnedEventId],
) -> Option<Attempt> {
	if matches!(batch, Batch::Deferred { .. }) {
		return None;
	}

	let Attempt { seed, anchor, asked, remaining } = attempt;
	let charged = remaining.saturating_sub(1);
	let anchor: Candidates = match (&seed, batch) {
		| (Seed::Frontier(_), _) => anchor,
		| (_, Batch::Empty(origin)) => anchor
			.into_iter()
			.filter(|server| server != origin)
			.collect(),

		// The oldest event was answered, or none of its candidates answered.
		| _ => Candidates::new(),
	};

	let stuck = match (&seed, batch) {
		| (Seed::Frontier(seed), Batch::Empty(_)) => frontier.contains(seed),
		| (Seed::Frontier(_), Batch::Unanswered) => true,
		| _ => false,
	};

	let next = frontier
		.iter()
		.find(|event_id| *event_id != oldest && !asked.contains(*event_id))
		.cloned();

	let reask = !anchor.is_empty();
	let oldest_open = reask && frontier.iter().any(|event_id| event_id == oldest);
	let (seed, remaining) = match (seed, batch, next) {
		| (Seed::Oldest, Batch::Empty(_) | Batch::Prepended, Some(next)) =>
			(Seed::Frontier(next), remaining),
		| (Seed::Oldest, Batch::Empty(_), None) => (Seed::Oldest, charged),
		| (Seed::Oldest, ..) => return None,
		| (Seed::Frontier(_), ..) if stuck && reask => (Seed::Fallback, charged),
		| (Seed::Fallback, Batch::Empty(_), _) if reask => (Seed::Fallback, charged),
		| (_, _, Some(next)) => (Seed::Frontier(next), charged),
		| (Seed::Frontier(_), ..) if oldest_open => (Seed::Fallback, charged),
		| _ => return None,
	};

	let asked = match &seed {
		| Seed::Oldest | Seed::Fallback => asked,
		| Seed::Frontier(seed) => ask(asked, seed.clone()),
	};

	// A frontier seed is asked of every candidate, and there is at least one.
	let due = remaining > 0 && (matches!(seed, Seed::Frontier(_)) || reask);

	due.then_some(Attempt { seed, anchor, asked, remaining })
}

fn ask(mut asked: Passed, seed: OwnedEventId) -> Passed {
	asked.insert(seed);
	asked
}

#[implement(super::Service)]
/// Finds the nearest event to a timestamp with a federation fallback.
///
/// A remote claim of a closer event this server lacks prompts one ordinary
/// backfill, which asks from the room's oldest event so that history grows
/// without a gap. The answer is then the nearest event held, whatever the
/// claim said: for a target further back than that backfill reached, a forward
/// search answers with an event past it and a backward search may find none.
pub async fn get_event_id_near_ts_with_fallback(
	&self,
	room_id: &RoomId,
	ts: MilliSecondsSinceUnixEpoch,
	dir: Direction,
) -> Result<(MilliSecondsSinceUnixEpoch, OwnedEventId)> {
	let local = self.get_event_id_near_ts(room_id, ts, dir).await;

	let federate = match &local {
		| Err(_) => true,
		| Ok((_, event_id)) =>
			dir == Direction::Forward && self.is_start_edge_hit(room_id, event_id).await,
	};

	if !federate {
		return local;
	}

	let candidates = self.backfill_candidates(room_id).await;

	if candidates.is_empty() {
		return local;
	}

	let opts = Opts::new(Op::TimestampToEvent, room_id.to_owned())
		.ts(ts)
		.dir(dir)
		.candidates(candidates)
		.checks(false);

	let Ok(outcome) = self.services.fetcher.fetch(opts).await else {
		return local;
	};

	let Ok(TimestampHit { event_id, origin_server_ts }) = serde_json::from_slice(&outcome.bytes)
	else {
		return local;
	};

	if let Ok((local_ts, local_id)) = &local
		&& !nearer(dir, origin_server_ts, *local_ts)
	{
		return Ok((*local_ts, local_id.clone()));
	}

	// Asked from the room's oldest event, never from the claimed one: a stretch
	// placed apart from the history held strands every event between the two.
	if self.get_pdu_count(&event_id).await.is_err() {
		self.backfill_if_required(room_id, PduCount::min())
			.inspect_err(|error| debug_warn!(%room_id, ?error, "timestamp backfill failed"))
			.await
			.ok();
	}

	self.get_event_id_near_ts(room_id, ts, dir).await
}

#[implement(super::Service)]
async fn is_start_edge_hit(&self, room_id: &RoomId, event_id: &EventId) -> bool {
	self.first_item_in_room(room_id)
		.await
		.is_ok_and(|(_, first)| {
			*first.event_type() != TimelineEventType::RoomCreate && first.event_id() == event_id
		})
}

fn nearer(dir: Direction, a: MilliSecondsSinceUnixEpoch, b: MilliSecondsSinceUnixEpoch) -> bool {
	match dir {
		| Direction::Forward => a < b,
		| Direction::Backward => a > b,
	}
}

/// Fetches one remote event and persists it through the backfill path.
///
/// Fetcher checks are disabled only for retrieval; `backfill_event`
/// performs signature, hash, and authorization validation. An answer holding
/// another event is refused, since placing the room's create event would end its
/// history here. An event already
/// accepted, a soft-failed one, or one the room's policy server does not
/// recommend completes successfully without insertion, while any other stored
/// outlier is still validated and promoted.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn fetch_remote_event(&self, room_id: &RoomId, event_id: &EventId) -> Result {
	let opts = Opts::new(Op::Event, room_id.to_owned())
		.event_id(event_id.to_owned())
		.checks(false);

	let outcome = self.services.fetcher.fetch(opts).await?;

	let pdu: Box<RawJsonValue> = serde_json::from_slice(&outcome.bytes)?;

	let event = self
		.services
		.event_handler
		.parse_answer(room_id, &pdu)
		.await?;

	if event.0 != event_id {
		return Err!(BadServerResponse("{} was sent for {event_id}", event.0));
	}

	self.backfill_event(room_id, &outcome.origin, event)
		.await?;

	Ok(())
}

/// Validates and inserts one remotely supplied event as backfilled history.
///
/// An already accepted duplicate is skipped without insertion, as is a
/// soft-failed event, which stays the outlier it was stored as, and one the
/// room's policy server refuses. A refusal marks the event soft-failed only
/// while the event is still outside the timeline and its room keeps the short
/// id read before the policy server was asked. An event the policy server
/// gives no verdict on is deferred. Any other new event or stored outlier
/// receives a negative backfill count, moves to accepted storage, updates its
/// timestamp and ID indexes, and adds searchable message or topic content, in
/// one write. One whose room was deleted while it was checked is skipped. A
/// stored redaction of the event applies in that write and is weighed again
/// after it (MSC1659). A redaction's own write redacts the event it names, in
/// the timeline or held outside it, and records the redaction for an event not
/// yet placed. One whose event was placed while it was checked is deferred. A
/// membership change is stored naming the membership it replaced.
#[implement(super::Service)]
#[tracing::instrument(skip(self, pdu), level = "debug")]
pub async fn backfill_pdu(
	&self,
	room_id: &RoomId,
	origin: &ServerName,
	pdu: Box<RawJsonValue>,
) -> Result<Backfilled> {
	let event = self
		.services
		.event_handler
		.parse_answer(room_id, &pdu)
		.await?;

	self.backfill_event(room_id, origin, event).await
}

/// Backfills an event as [`Self::backfill_pdu`] does, once it is parsed for the
/// room.
///
/// The caller looks up the room's version, which can wait on the room's
/// federation lock taken here, and compares the event's ID where it asked for
/// one event.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
		%origin,
		%event_id,
	),
)]
async fn backfill_event(
	&self,
	room_id: &RoomId,
	origin: &ServerName,
	(event_id, value): Requested,
) -> Result<Backfilled> {
	// Lock so we cannot backfill the same pdu twice at the same time.
	let mutex_lock = self
		.services
		.event_handler
		.mutex_federation
		.lock(room_id)
		.await;

	let soft_failed = self
		.services
		.pdu_metadata
		.get_soft_failed_outlier(room_id, &event_id)
		.await
		.present()?
		.is_some();

	// Ahead of ingestion, so the remote copy never replaces the stored outlier; a
	// failed read errs rather than letting the copy in.
	if soft_failed {
		debug!(%event_id, "Soft-failed event stays out of backfilled history");
		return Ok(Backfilled::Skipped);
	}

	let existed = self
		.services
		.event_handler
		.handle_incoming_pdu(origin, room_id, &event_id, value, false)
		.await?
		.map(at!(1))
		.is_some_and(is_false!());

	// Bail if the PDU already exists; a duplicate insertion is not good.
	if existed {
		return Ok(Backfilled::Skipped);
	}

	let pdu = self.get_pdu(&event_id);

	let value = self.get_pdu_json(&event_id);

	let shortroomid = self.services.short.get_shortroomid(room_id);

	let (pdu, value, shortroomid) = try_join3(pdu, value, shortroomid).await?;

	// Asked before the insert lock, so no `/sign` round trip ever holds it.
	let (check, value) = self.policy_check(&pdu, value).await;

	if let Some(withheld) = self.withhold(&pdu, check, shortroomid).await? {
		return Ok(withheld);
	}

	let redacts = self
		.redaction_target(&pdu)
		.await?
		.filter(|target| *target != event_id);

	let target = redacts.as_deref();

	// Applying a redaction rewrites its target's thread root, which takes this lock.
	let state_lock = self
		.is_placed(target)
		.await?
		.then_async(|| self.services.state.mutex.lock(room_id))
		.await;

	let Some(event) = self.lock_unplaced(&event_id, target).await? else {
		return Ok(Backfilled::Skipped);
	};

	// Ahead of the event's own redaction, which drops what is filled here.
	let value = self.with_replaced_member(&pdu, value).await;

	// MSC1659: newest first, a redaction usually arrives before its target.
	let (value, arrival) = self.redaction_on_arrival(&pdu, value).await?;
	let reason = arrival.redacted().unwrap_or(&pdu);
	let (pending, applies_to) = match self.is_placed(target).await? {
		| true => (None, redacts),
		| false => (redacts, None),
	};

	// The state lock comes before the guards held here, so a later offer takes it.
	if applies_to.is_some() && state_lock.is_none() {
		debug!(%event_id, "Its target was placed while backfill checked it");
		return Ok(Backfilled::Deferred);
	}

	let held = pending
		.as_deref()
		.map_async(|target| self.redacted_held(target, reason))
		.await
		.transpose()?
		.flatten();

	let insert_lock = self.mutex_insert.lock(room_id).await;

	// Room deletion holds this lock through its sweeps and short id removal, so a
	// stale prepend cannot outlive the deleted room.
	let unchanged = self
		.same_generation(room_id, &event_id, shortroomid)
		.await?;

	if !unchanged {
		return Ok(Backfilled::Skipped);
	}

	let redaction = applies_to
		.map_async(|target| {
			self.prepare_late_redaction(target, reason, shortroomid)
				.boxed() // cold arm
		})
		.await
		.transpose()?
		.flatten();

	// Either may empty a state event the cached space summary was built from.
	let applies = held.is_some() || redaction.is_some();

	// Locked before the count is taken, as an append does.
	let counters = self
		.services
		.pusher
		.lock_counter_classes(
			redaction.iter().flat_map(Redaction::notified),
			redaction.iter().flat_map(Redaction::highlighted),
		)
		.await;

	// A pdu_id is not returned from handle_incoming_pdu() when accepting a new
	// event on this codepath. The pdu_id is instead created here in ℤ−
	let next_count = self.services.globals.next_count();
	let count = i64::try_from(*next_count)?;
	let pdu_id: RawPduId = PduId {
		shortroomid,
		count: PduCount::Backfilled(validated!(0 - count)),
	}
	.into();

	let txn = self.backfill_txn(&pdu_id, &pdu, &value);
	let txn = self.stage_arrival(txn, &arrival, &pdu);
	let txn = match &pending {
		| None => txn,
		| Some(target) => {
			let txn = held
				.into_iter()
				.fold(txn, |txn, held| self.stage_held(txn, target, &held));

			self.stage_pending(txn, room_id, target, &event_id)
		},
	};

	let staging = self
		.services
		.obligations
		.staging(Some(next_count));

	let (txn, staging, redacted) = match redaction {
		| None => (txn, staging, Ok(None)),
		| Some(redaction) => {
			let staged =
				self.stage_prepared_redaction(txn, redaction, &counters, staging, reason);

			staged.boxed().await // cold arm
		},
	};

	redacted?;
	txn.execute();

	if applies {
		self.services.spaces.cache_evict(room_id);
	}

	self.release_pending(room_id, &arrival);
	drop(counters);
	drop(insert_lock);
	drop(event);

	// Retires the count, which an adoption record waits for, before the state lock goes.
	drop(staging);
	drop(state_lock);
	drop(mutex_lock);

	debug!("Prepended backfill pdu");
	Ok(Backfilled::Prepended)
}

/// Whether the event a backfilled redaction names, if any, has a timeline
/// position.
///
/// The answer stands only while the caller holds that event's guard.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn is_placed(&self, redacts: Option<&EventId>) -> Result<bool> {
	let position = redacts
		.map_async(|target| self.get_pdu_id(target).map(NotFound::present))
		.await
		.transpose()?
		.flatten();

	Ok(position.is_some())
}

/// Builds the write that places a backfilled event, its search rows and its
/// sticky entry.
///
/// A crash cannot leave an accepted backfilled event with only part of its
/// search index, and backfill stages no record for a run to finish later.
#[implement(super::Service)]
pub(super) fn backfill_txn(
	&self,
	pdu_id: &RawPduId,
	pdu: &PduEvent,
	json: &CanonicalJsonObject,
) -> Txn {
	let mut txn = self.db.db.txn();
	let event_id = pdu.event_id();

	self.stage_json(&mut txn, pdu_id, json);
	txn.insert_raw(&self.db.eventid_pduid, event_id, pdu_id);
	txn.del_raw(&self.db.eventid_outlierpdu, event_id);

	let count_key = bias_count(pdu_id.count());
	let key = (pdu.room_id(), u64::from(pdu.origin_server_ts), count_key);

	txn.put_raw(&self.db.roomid_tscount_pducount, key, pdu_id.count());

	self.services.sticky.stage(&mut txn, pdu_id, pdu);

	if let Some(text) = stored_indexed_text(json) {
		self.services
			.search
			.stage_index(&mut txn, pdu_id, &text);
	}

	txn
}
