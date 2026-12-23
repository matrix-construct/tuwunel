use std::{collections::HashMap, iter::once, time::Duration};

use futures::{
	FutureExt, StreamExt, TryStreamExt,
	stream::{FuturesOrdered, FuturesUnordered},
};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId,
	RoomVersionId, int, uint,
};
use serde_json::value::RawValue as RawJsonValue;
use tokio::time::{Instant, timeout_at};
use tuwunel_core::{
	Result, debug_warn, err, implement,
	utils::{
		BoolExt,
		stream::{IterStream, automatic_width},
	},
};
use tuwunel_matrix::{
	Event, PduEvent,
	event::gen_event_id,
	pdu::{MAX_PREV_EVENTS, check_local_size, check_room_id},
	room::state::resolution::topological_sort,
};

use super::eval::Eval;
use crate::fetcher::{EventWindow, Op, Opts};

pub(super) type Pdus = HashMap<OwnedEventId, (PduEvent, CanonicalJsonObject)>;

/// An incoming event's missing previous events, walked backwards.
///
/// The incoming event's handler upgrades the walked events and records
/// `capped` in the prev-walk counters.
pub(super) struct PrevFetch {
	/// Walked event ids in topological order, including placeholders for events
	/// that failed to fetch or fell past the cap.
	pub(super) sorted: Vec<OwnedEventId>,

	/// Fetched PDUs of the walked events.
	pub(super) pdus: Pdus,

	/// Whether the `max_fetch_prev_events` cap cut the walk.
	pub(super) capped: bool,
}

/// Walk an incoming event's missing previous events backwards.
///
/// Each fetched event queues its own missing previous events in turn, until
/// they reach the timeline, predate the room, or exceed the
/// `max_fetch_prev_events` cap.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%origin,
		events = %initial_set.clone().count(),
	),
)]
pub(super) async fn fetch_prev<'a, Events>(
	&self,
	eval @ Eval { origin, room_id, room_version, .. }: Eval<'_>,
	first_normal_ts: MilliSecondsSinceUnixEpoch,
	initial_set: Events,
) -> Result<PrevFetch>
where
	Events: Iterator<Item = &'a EventId> + Clone + Send,
{
	let has_gap = initial_set
		.clone()
		.stream()
		.any(async |event_id| !self.services.timeline.pdu_exists(event_id).await)
		.await;

	let wait_ms = self
		.services
		.server
		.config
		.federation
		.history
		.fetch_prev_wait_ms;

	let has_gap = (has_gap && wait_ms > 0)
		.then_async(|| self.await_prev_gap(initial_set.clone(), Duration::from_millis(wait_ms)))
		.await
		.unwrap_or(has_gap);

	has_gap
		.then_async(|| self.prefetch_missing_events(eval))
		.await;

	let mut todo_outlier_stack: FuturesOrdered<_> = initial_set
		.try_stream()
		.map_ok(ToOwned::to_owned)
		.try_filter_map(async |event_id| {
			// A prev event already in the timeline is not walked below, so its room is
			// checked here instead.
			match self
				.services
				.timeline
				.get_non_outlier_pdu(&event_id)
				.await
			{
				| Ok(pdu) => check_room_id(&pdu, room_id).map(|()| None),
				| Err(_) => Ok(Some(event_id)),
			}
		})
		.map_ok(async |event_id| {
			let events = once(event_id.as_ref());
			let auth = self.fetch_auth(eval, events).await;

			(event_id, auth)
		})
		.map_ok(FutureExt::boxed) // heterogeneous FuturesOrdered
		.try_collect()
		.await?;

	let limit: usize = self
		.services
		.server
		.config
		.federation
		.history
		.max_fetch_prev_events
		.into();

	let mut amount = 0_usize;
	let mut pdus = HashMap::new();
	let mut graph: HashMap<OwnedEventId, _> = HashMap::with_capacity(todo_outlier_stack.len());

	while let Some((prev_event_id, mut outlier)) = todo_outlier_stack.next().await {
		self.services.server.check_running()?;

		let Some((pdu, mut json_opt)) = outlier.pop() else {
			// Fetch and handle failed
			graph.insert(prev_event_id.clone(), Default::default());
			continue;
		};

		check_room_id(&pdu, room_id)?;

		if amount > limit {
			// keep counting so the capped check below sees the cut
			amount = amount.saturating_add(1);
			graph.insert(prev_event_id.clone(), Default::default());
			continue;
		}

		if json_opt.is_none() {
			json_opt = self
				.held_outlier_json(&prev_event_id, room_version)
				.await;
		}

		let Some(json) = json_opt else {
			// No held copy to reuse, and this was not fetched over federation
			graph.insert(prev_event_id.clone(), Default::default());
			continue;
		};

		// handle_prev_pdu upgrades events this old too, so their prev events must be
		// walked and room-checked as well.
		if pdu.origin_server_ts() >= first_normal_ts {
			amount = amount.saturating_add(1);
			debug_assert!(
				pdu.prev_events().count() <= MAX_PREV_EVENTS,
				"PduEvent {prev_event_id} has too many prev_events"
			);

			for prev_prev in pdu.prev_events() {
				if graph.contains_key(prev_prev) {
					continue;
				}

				let prev_prev = prev_prev.to_owned();
				let fetch = async move {
					let fetch = self
						.fetch_auth(eval, once(prev_prev.as_ref()))
						.await;

					(prev_prev, fetch)
				};

				todo_outlier_stack.push_back(fetch.boxed()); // heterogeneous FuturesOrdered
			}

			graph.insert(
				prev_event_id.clone(),
				pdu.prev_events().map(ToOwned::to_owned).collect(),
			);
		} else {
			// Time based check failed
			graph.insert(prev_event_id.clone(), Default::default());
		}

		pdus.insert(prev_event_id.clone(), (pdu, json));
	}

	let event_fetch = async |event_id: OwnedEventId| {
		let origin_server_ts = pdus
			.get(&event_id)
			.map_or_else(|| uint!(0), |info| info.0.origin_server_ts().get());

		// This return value is the key used for sorting events,
		// events are then sorted by power level, time,
		// and lexically by event_id.
		Ok((int!(0).into(), MilliSecondsSinceUnixEpoch(origin_server_ts)))
	};

	let graph_len = graph.len();
	let sorted = topological_sort(graph, &event_fetch)
		.await
		.map_err(|e| err!(Database(error!("Error sorting prev events: {e}"))))?;

	debug_assert_eq!(
		sorted.len(),
		graph_len,
		"topological sort returned a different number of outputs than inputs"
	);

	debug_assert!(
		sorted.len() >= pdus.len(),
		"returned topologically sorted events differ from pdus"
	);

	// at most limit + 1 events are admitted, so more means one was cut
	let capped = amount > limit.saturating_add(1);

	Ok(PrevFetch { sorted, pdus, capped })
}

#[implement(super::Service)]
async fn await_prev_gap<'a, Events>(&self, initial_set: Events, wait: Duration) -> bool
where
	Events: Iterator<Item = &'a EventId> + Send,
{
	let deadline = Instant::now()
		.checked_add(wait)
		.expect("wait deadline overflows");

	// Each watcher registers before its existence recheck, so a prev that
	// arrives during the recheck still wakes us.
	let pending: FuturesUnordered<_> = initial_set
		.map(|event_id| (event_id, self.services.timeline.watch_event(event_id)))
		.stream()
		.filter_map(async |(event_id, watcher)| {
			(!self.services.timeline.pdu_exists(event_id).await).then_some(watcher)
		})
		.collect()
		.await;

	if pending.is_empty() {
		return false;
	}

	timeout_at(deadline, pending.count())
		.await
		.is_err()
}

/// Reads a held outlier's stored JSON, unless its federation form exceeds the
/// event size limit.
///
/// Receipt measures every event, but a release before 2.1.1 could store one
/// unmeasured.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn held_outlier_json(
	&self,
	event_id: &EventId,
	room_version: &RoomVersionId,
) -> Option<CanonicalJsonObject> {
	let fits = |json: &CanonicalJsonObject| {
		check_local_size(json, room_version)
			.inspect_err(|error| debug_warn!(%event_id, %error, "Held outlier not reused"))
			.is_ok()
	};

	self.services
		.timeline
		.get_outlier_pdu_json(event_id)
		.map(|json| json.ok().filter(fits))
		.await
}

/// Fill the prev gap below `incoming_event_id` with one `/get_missing_events`
/// batch, landing each returned event as a local outlier so the per-event walk
/// resolves it without a federation fetch. `latest_events` is the held event
/// the server walks back from, bounded by our forward extremities so it returns
/// only the gap; best effort, so a failed batch or rejected event just leaves
/// that id for the walk.
#[implement(super::Service)]
#[tracing::instrument(name = "missing", level = "debug", skip_all)]
async fn prefetch_missing_events(
	&self,
	eval @ Eval {
		origin,
		room_id,
		event_id: incoming_event_id,
		room_version,
		..
	}: Eval<'_>,
) {
	let boundary: EventWindow = self
		.services
		.state
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	let opts = Opts::new(Op::MissingEvents, room_id.to_owned())
		.latest_events([incoming_event_id.to_owned()])
		.earliest_events(boundary)
		.hint(origin.to_owned())
		.room_version(room_version.to_owned())
		.attempt_limit(super::EVENT_FETCH_ATTEMPT_LIMIT)
		.fanout_for_op();

	let Ok(outcome) = self.services.fetcher.fetch(opts).await else {
		return;
	};

	let Ok(events) = serde_json::from_slice::<Vec<Box<RawJsonValue>>>(&outcome.bytes) else {
		return;
	};

	events
		.into_iter()
		.stream()
		.for_each_concurrent(automatic_width(), async |pdu| {
			self.land_missing_event(eval, &pdu)
				.map(Result::ok)
				.await;
		})
		.await;
}

/// Authenticate and persist one event from the missing-events batch as an
/// outlier, deriving its id from content rather than trusting a requested id.
#[implement(super::Service)]
#[tracing::instrument(name = "land", level = "trace", skip_all)]
async fn land_missing_event(
	&self,
	eval @ Eval { room_id, room_version, .. }: Eval<'_>,
	pdu: &RawJsonValue,
) -> Result {
	let value: CanonicalJsonObject = serde_json::from_str(pdu.get())
		.map_err(|e| err!(BadServerResponse("missing-events pdu is not canonical json: {e}")))?;

	value
		.get("room_id")
		.and_then(CanonicalJsonValue::as_str)
		.is_some_and(|id| id == room_id.as_str())
		.then_some(())
		.ok_or_else(|| {
			err!(Request(InvalidParam("missing-events pdu is for a different room")))
		})?;

	let event_id = gen_event_id(&value, room_version)?;
	let missing = Eval {
		event_id: &event_id,
		auth_events_known: false,
		..eval
	};

	// cold arm: missing events
	Box::pin(self.handle_outlier_pdu(missing, value))
		.await
		.map(|_| ())
}
