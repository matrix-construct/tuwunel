//! Times federated events through the state derivation at their prev events.
//!
//! Each round holds a message on the last round's final event, two name
//! changes on that message, which share the state before them, and a message
//! on both name changes. The first three take the one-prev derivation and the
//! last the multi-prev one. Every event is signed and stored as an outlier
//! before the clock starts, so a run times the handler alone and prints one
//! line: the throughput, then each derivation's latency percentiles.

// The bench's own future over its service calls exceeds the pin's default limit.
#![recursion_limit = "256"]

use std::time::{Duration, Instant};

use futures::{TryFutureExt, TryStreamExt, future::join};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Err, Result, at,
	ruma::{
		CanonicalJsonObject, EventId, OwnedRoomId, RoomId, RoomVersionId, UserId,
		events::room::{
			create::RoomCreateEventContent,
			member::{MembershipState, RoomMemberEventContent},
			message::RoomMessageEventContent,
			name::RoomNameEventContent,
			power_levels::RoomPowerLevelsEventContent,
		},
		serde::Raw,
	},
	utils::{
		stream::{IterStream, TryReadyExt},
		string::to_small_string,
	},
};
use tuwunel_matrix::{
	PduEvent,
	pdu::{PduBuilder, into_outgoing_federation},
};
use tuwunel_service::Services;

/// One held event and the derivation its prevs take.
type Held = (Derivation, PduEvent, CanonicalJsonObject);

const ROUNDS: usize = 256;

/// Seeded state entries, so each derivation loads a state of some size.
const SEED_STATE: usize = 512;

const SEED_TYPE: &str = "org.tuwunel.bench.seed";

const ROOM_VERSION: RoomVersionId = RoomVersionId::V11;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Derivation {
	DegreeOne,
	Resolved,
}

fn main() -> Result {
	let args = Args::default_test(&["fresh", "cleanup"]).with_option("listening=false");
	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let outcome = runtime.block_on(async {
		let services = async_start(&server).await?;
		let session = async {
			let outcome = bench(&services).await;
			let shutdown = server.server.shutdown();

			outcome.and(shutdown)
		};

		let (running, outcome) = join(async_run(&server), session).await;

		drop(services);

		async_stop(&server)
			.await
			.and(running)
			.and(outcome)
	});

	drop(runtime);

	outcome
}

async fn bench(services: &Services) -> Result {
	let room_id = seed_room(services).await?;
	let held: Vec<[Held; 4]> = (0..ROUNDS)
		.try_stream()
		.and_then(|round| hold_round(services, &room_id, round))
		.try_collect()
		.await?;

	let walks = services
		.event_handler
		.state_local_metrics()
		.walk_attempts;

	let started = Instant::now();
	let latencies = held
		.into_iter()
		.flatten()
		.try_stream()
		.and_then(|held| deliver(services, &room_id, held))
		.ready_try_fold(Vec::with_capacity(ROUNDS.saturating_mul(4)), |mut latencies, latency| {
			latencies.push(latency);
			Ok(latencies)
		})
		.await?;

	let total = started.elapsed();
	let walked = services
		.event_handler
		.state_local_metrics()
		.walk_attempts;

	// A local walk would mean some event never took the derivation it is timed under.
	if walked != walks {
		return Err!("Events fell back to the local walk; the derivations were not timed.");
	}

	report(&latencies, total)
}

async fn seed_room(services: &Services) -> Result<OwnedRoomId> {
	let room_id = RoomId::new_v1(services.globals.server_name());
	let sender: &UserId = services.globals.server_user.as_ref();
	let create = RoomCreateEventContent {
		room_version: ROOM_VERSION,
		..RoomCreateEventContent::new_v11()
	};

	let power_levels = RoomPowerLevelsEventContent {
		users: [(sender.to_owned(), 100.into())].into(),
		..Default::default()
	};

	let content = Raw::new(&CanonicalJsonObject::new())?;
	let seed = |key: usize| PduBuilder {
		event_type: SEED_TYPE.into(),
		content: content.clone(),
		state_key: Some(to_small_string(key)),
		..PduBuilder::default()
	};

	let builders = [
		PduBuilder::state(String::new(), &create),
		PduBuilder::state(sender.as_str(), &RoomMemberEventContent::new(MembershipState::Join)),
		PduBuilder::state(String::new(), &power_levels),
	]
	.into_iter()
	.chain((0..SEED_STATE).map(seed));

	services
		.short
		.get_or_create_shortroomid(&room_id)
		.await?;

	let state_lock = services.state.mutex.lock(&room_id).await;

	builders
		.try_stream()
		.and_then(|builder| {
			services
				.timeline
				.build_and_append_pdu(builder, sender, &room_id, &state_lock)
		})
		.ready_try_for_each(|_| Ok(()))
		.await?;

	Ok(room_id)
}

/// Signs and holds one round; the room's extremity ends on its last event.
async fn hold_round(services: &Services, room_id: &RoomId, round: usize) -> Result<[Held; 4]> {
	let (head, head_json) = hold(services, room_id, message(round, "head")).await?;

	set_extremities(services, room_id, [head.event_id.as_ref()]).await;

	let (left, left_json) = hold(services, room_id, name(round, "left")).await?;
	let (right, right_json) = hold(services, room_id, name(round, "right")).await?;

	set_extremities(services, room_id, [left.event_id.as_ref(), right.event_id.as_ref()]).await;

	let (top, top_json) = hold(services, room_id, message(round, "top")).await?;

	set_extremities(services, room_id, [top.event_id.as_ref()]).await;

	Ok([
		(Derivation::DegreeOne, head, head_json),
		(Derivation::DegreeOne, left, left_json),
		(Derivation::DegreeOne, right, right_json),
		(Derivation::Resolved, top, top_json),
	])
}

fn message(round: usize, position: &str) -> PduBuilder {
	let body = format!("round {round} {position}");

	PduBuilder::timeline(&RoomMessageEventContent::text_plain(body))
}

fn name(round: usize, side: &str) -> PduBuilder {
	let name = format!("round {round} {side}");

	PduBuilder::state(String::new(), &RoomNameEventContent::new(name))
}

/// Signs an event on the room's extremities and stores it as an outlier.
///
/// The outlier gives the next event signed over it a depth, while the event
/// stays out of the timeline until it is delivered. The caller moves the
/// extremities, since a round signs two events over one.
async fn hold(
	services: &Services,
	room_id: &RoomId,
	builder: PduBuilder,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	let sender = services.globals.server_user.as_ref();
	let state_lock = services.state.mutex.lock(room_id).await;
	let (event, json) = services
		.timeline
		.create_hash_and_sign_event(builder, sender, room_id, &state_lock)
		.await?;

	services
		.timeline
		.add_pdu_outlier(&event.event_id, &json);

	Ok((event, json))
}

async fn set_extremities<const N: usize>(
	services: &Services,
	room_id: &RoomId,
	event_ids: [&EventId; N],
) {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.state
		.set_forward_extremities(room_id, event_ids.into_iter(), &state_lock)
		.await
		.expect("the forward extremities are replaced");
}

/// Hands one held event to the federation handler, timing the handler alone.
///
/// The clock covers the handler's call only: converting the event to its
/// outgoing form and checking that it was accepted fall outside it.
async fn deliver(
	services: &Services,
	room_id: &RoomId,
	(derivation, event, json): Held,
) -> Result<(Derivation, Duration)> {
	let json = into_outgoing_federation(json, &ROOM_VERSION);
	let started = Instant::now();
	let handled = services
		.event_handler
		.handle_incoming_pdu(services.globals.server_name(), room_id, &event.event_id, json, true)
		.await?;

	let latency = started.elapsed();

	if handled.is_none() {
		return Err!("{} was not accepted", event.event_id);
	}

	if derivation == Derivation::Resolved && !shares_before(services, &event).await? {
		return Err!("The prevs of {} have different states before them", event.event_id);
	}

	Ok((derivation, latency))
}

/// Reports whether all of an event's prev events have one state before them.
async fn shares_before(services: &Services, event: &PduEvent) -> Result<bool> {
	event
		.prev_events
		.iter()
		.try_stream()
		.and_then(|prev| services.state.pdu_shortstatehash(prev))
		.ready_try_fold((None, true), |(first, shared), before| {
			let first = first.unwrap_or(before);

			Ok((Some(first), shared && before == first))
		})
		.map_ok(at!(1))
		.await
}

fn report(latencies: &[(Derivation, Duration)], total: Duration) -> Result {
	let events = u32::try_from(latencies.len())?;
	let per_second = f64::from(events) / total.as_secs_f64();
	let of = |derivation: Derivation| {
		let samples = latencies
			.iter()
			.filter(|(taken, _)| *taken == derivation)
			.map(at!(1))
			.collect();

		sorted(samples)
	};

	let all = sorted(latencies.iter().map(at!(1)).collect());
	let degree_one = of(Derivation::DegreeOne);
	let resolved = of(Derivation::Resolved);

	println!(
		"federation events={events} seconds={:.3} per_second={per_second:.1} p50_us={} \
		 p99_us={} one_prev_p50_us={} one_prev_p99_us={} multi_prev_p50_us={} \
		 multi_prev_p99_us={}",
		total.as_secs_f64(),
		micros(&all, 50),
		micros(&all, 99),
		micros(&degree_one, 50),
		micros(&degree_one, 99),
		micros(&resolved, 50),
		micros(&resolved, 99),
	);

	Ok(())
}

fn sorted(mut latencies: Vec<Duration>) -> Vec<Duration> {
	latencies.sort_unstable();
	latencies
}

/// The nearest-rank percentile of sorted latencies, in microseconds.
fn micros(sorted: &[Duration], percent: usize) -> u128 {
	let rank = sorted
		.len()
		.saturating_mul(percent)
		.div_ceil(100)
		.saturating_sub(1);

	sorted.get(rank).map_or(0, Duration::as_micros)
}
