use std::{
	sync::atomic::{AtomicU64, Ordering},
	time::Duration,
};

use futures::TryStreamExt;
use ruma::{OwnedRoomId, RoomId, room_id};
use tokio::{
	sync::watch::Sender,
	time::{sleep, timeout},
};
use tuwunel_core::{Result, config::Figment, utils::time::now_millis};
use tuwunel_matrix::pdu::RawPduId;

use super::{
	super::{
		key::{decode, encode, park, tag, unpark},
		parked::{RETRIES, delay},
	},
	UNKNOWN, normal, seed_event,
	worker::{
		WAIT, event_at, outstanding, ran, reached_park, retired, runs_now, seed_record,
		with_worker,
	},
};
use crate::{
	Service as _, Services,
	test_utils::{fixture, pdu_id, phased_fixture},
};

/// A parked record's event, then when it is next due, in Unix milliseconds,
/// then how many of its runs have failed.
type ParkedRow = (RawPduId, u64, u32);

/// How long a test watches an idle worker for reads it should not make.
const QUIET: Duration = Duration::from_millis(200);

/// A minute, the wait before a parked record's first retry, in milliseconds.
const MINUTE: u64 = 60_000;

/// Rooms whose records keep failing, more than a tick retries.
const ROOMS: u64 = 100;

#[tokio::test]
async fn failed_run_parks_and_its_lane_goes_on() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let failed = pdu_id(retired(services));
	let next = pdu_id(retired(services));

	services
		.obligations
		.hooks
		.failing
		.store(1, Ordering::Relaxed);

	let before = now_millis();
	let runs = with_worker(services, async {
		seed_record(services, one, failed);
		seed_record(services, one, next);
		ran(services, 1).await
	})
	.await;

	let after = now_millis();
	let parked = parked(services).await?;
	let due = before.saturating_add(MINUTE)..=after.saturating_add(MINUTE);

	assert_eq!(runs, [next], "the lane goes on past the failed record");
	assert!(outstanding(services).await?.is_empty(), "which leaves its lane");
	assert!(
		parked
			.iter()
			.map(|&(id, _, attempts)| (id, attempts))
			.eq([(failed, 1)]),
		"for the parked map, after one attempt"
	);

	assert!(parked.iter().all(|(_, at, _)| due.contains(at)), "due a minute after it failed");

	let usage = memory_usage(services).await;

	assert!(usage.contains("- obligation_parked: 1\n"), "the report counts the park");
	assert!(usage.contains("- obligation_runs: 1\n"), "and the run");

	Ok(())
}

#[tokio::test]
async fn sweep_retries_a_due_record_with_no_traffic() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let hooks = &services.obligations.hooks;
	let one = room_id!("!one:localhost");
	let failed = pdu_id(retired(services));
	let gone = pdu_id(retired(services));
	let parked_rows = &services.db["roomeffectpdu_parked"];

	parked_rows.insert(&encode(&gone, tag::PROBE), park(0, 3, &[]));
	hooks.failing.store(1, Ordering::Relaxed);

	let runs = with_worker(services, async {
		seed_record(services, one, failed);
		reached(&hooks.parks, 1).await;

		// A zero deadline makes the record due on the given tick.
		parked_rows.insert(&encode(&failed, tag::PROBE), park(0, 1, &[]));
		tick(services).await;
		runs_now(services)
	})
	.await;

	let counters = &services.obligations.counters;

	assert_eq!(runs, [failed], "the sweep runs the record, with no traffic");
	assert!(parked(services).await?.is_empty(), "and the parked rows go");
	assert_eq!(count(&counters.retried), 2, "each retried once");
	assert_eq!(count(&counters.gone), 1, "the one whose event is gone counted as such");

	Ok(())
}

#[tokio::test]
async fn retry_leaves_a_row_put_off_after_the_sweep_found_it_due() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let hooks = &services.obligations.hooks;
	let id = pdu_id(retired(services));
	let key = encode(&id, tag::PROBE);
	let parked_rows = &services.db["roomeffectpdu_parked"];

	seed_event(services, room_id!("!one:localhost"), &event_at(id), id)?;
	parked_rows.insert(&key, park(0, 1, &[]));

	let held = hooks.park.lock().await;

	with_worker(services, async {
		hooks.tick.notify_one();
		reached_park(services).await;

		// The record's lane failed it again meanwhile, putting its retry off.
		parked_rows.insert(&key, park(u64::MAX, 2, &[]));
		drop(held);
		reached(&hooks.sweeps, 1).await;
	})
	.await;

	assert!(
		runs_now(services).is_empty(),
		"the retry finds the row put off and runs nothing"
	);
	assert_eq!(parked(services).await?, [(id, u64::MAX, 2)], "the row keeps its new time");

	Ok(())
}

#[tokio::test]
async fn parked_waits_survive_a_restart_and_a_tick_retries_at_most_its_cap() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let counters = &services.obligations.counters;
	let cap: u64 = RETRIES.try_into().expect("the cap fits");

	services
		.obligations
		.hooks
		.failing
		.store(usize::MAX, Ordering::Relaxed);

	if phase == 0 {
		for shortroomid in 1..=ROOMS {
			let id = normal(shortroomid, retired(services));

			seed_event(services, &room_at(shortroomid), &event_at(id), id)?;
			services.db["roomeffectpdu_parked"].insert(&encode(&id, tag::PROBE), park(0, 1, &[]));
		}

		with_worker(services, tick(services)).await;

		assert_eq!(count(&counters.retried), cap, "a tick retries at most its cap");

		return Ok(());
	}

	let now = now_millis();
	let doubled = now.saturating_add(MINUTE)..=now.saturating_add(MINUTE.saturating_mul(2));
	let (waiting, due): (Vec<_>, Vec<_>) = parked(services)
		.await?
		.into_iter()
		.partition(|&(_, at, _)| at > now);

	assert_eq!(waiting.len(), RETRIES, "the retried records keep their waits over a restart");
	assert!(
		waiting
			.iter()
			.all(|(_, at, attempts)| *attempts == 2 && doubled.contains(at)),
		"each doubled to two minutes"
	);

	assert!(
		due.iter()
			.all(|&(_, at, attempts)| at == 0 && attempts == 1),
		"the rest still due"
	);

	with_worker(services, tick(services)).await;

	assert_eq!(
		count(&counters.retried),
		ROOMS.saturating_sub(cap),
		"the next tick retries those due"
	);

	assert!(
		parked(services)
			.await?
			.iter()
			.all(|&(_, _, attempts)| attempts == 2),
		"each failing once more"
	);

	Ok(())
}

#[tokio::test]
async fn failed_reads_wait_for_the_tick_without_spinning() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let hooks = &services.obligations.hooks;
	let scanned = normal(2, retired(services));
	let hinted = pdu_id(retired(services));

	store_record(services, room_id!("!two:localhost"), scanned)?;
	hooks.unreadable.store(true, Ordering::Relaxed);

	let runs = with_worker(services, async {
		quiet_after(&hooks.reads, 1).await;
		hooks.unreadable.store(false, Ordering::Relaxed);
		tick(services).await;

		assert_eq!(ran(services, 1).await, [scanned], "the tick's rescan finds the record");

		let reads = idle(&hooks.reads).await;

		hooks.unreadable.store(true, Ordering::Relaxed);
		seed_record(services, room_id!("!one:localhost"), hinted);
		quiet_after(&hooks.reads, reads.saturating_add(1)).await;
		hooks.unreadable.store(false, Ordering::Relaxed);
		tick(services).await;
		ran(services, 2).await
	})
	.await;

	assert_eq!(runs, [scanned, hinted], "a failed lane's record runs after the tick's rescan");

	Ok(())
}

#[tokio::test]
async fn drain_reads_one_key_beside_parked_rows_and_an_unknown_lane() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let healthy = pdu_id(retired(services));
	let parked_rows = &services.db["roomeffectpdu_parked"];

	for position in 1_000_000..1_001_000 {
		parked_rows.insert(&encode(&normal(1, position), tag::PROBE), park(u64::MAX, 1, &[]));
	}

	store_record(services, one, healthy)?;
	services.db["roomeffectpdu_obligation"].insert(&encode(&healthy, UNKNOWN), b"");

	let runs = with_worker(services, ran(services, 1)).await;
	let visits = services
		.obligations
		.hooks
		.visits
		.load(Ordering::Relaxed);

	assert_eq!(runs, [healthy], "the healthy record runs");
	assert_eq!(visits, 3, "the scan reads a key per lane and the drain one per record");
	assert_eq!(
		count(&services.obligations.counters.unknown),
		1,
		"the unknown lane is counted as the scan passes it"
	);

	Ok(())
}

#[test]
fn waits_double_from_a_minute_up_to_six_hours() {
	let waits = [1, 2, 3, 9, 10, 64, u32::MAX].map(|attempts| (attempts, delay(attempts)));

	assert_eq!(
		waits,
		[
			(1, 60_000),
			(2, 120_000),
			(3, 240_000),
			(9, 15_360_000),
			(10, 21_600_000),
			(64, 21_600_000),
			(u32::MAX, 21_600_000),
		],
		"a minute after the first failure, doubled for each since, at most six hours"
	);
}

/// Stores a probe's record for a message at `id` in `room`, sending no hint,
/// as one whose hint was lost.
///
/// Only a scan of the map can find the record, at startup or on a tick.
fn store_record(services: &Services, room: &RoomId, id: RawPduId) -> Result {
	seed_event(services, room, &event_at(id), id)?;
	services.db["roomeffectpdu_obligation"].insert(&encode(&id, tag::PROBE), b"");

	Ok(())
}

/// Gives the worker a tick, then waits for the sweep it starts.
///
/// The sweep's retries have finished when it returns, so the caller can read
/// their results; a rescan the tick started may still be running.
async fn tick(services: &Services) {
	let hooks = &services.obligations.hooks;
	let sweeps = hooks.sweeps.borrow().saturating_add(1);

	hooks.tick.notify_one();
	reached(&hooks.sweeps, sweeps).await;
}

/// Waits for a hook's count to reach `count`, then checks it stays there while
/// the worker idles.
///
/// # Panics
///
/// When it moves on, as a worker re-reading a failing cursor would.
async fn quiet_after(counter: &Sender<usize>, count: usize) {
	reached(counter, count).await;
	sleep(QUIET).await;

	assert_eq!(*counter.borrow(), count, "a failed read is not retried in a loop");
}

/// Waits for a hook's count to stay still while the worker idles, returning it.
///
/// The count must hold for one whole [`QUIET`] wait, so reads still under way
/// as the call begins are counted before it returns.
///
/// # Panics
///
/// When it still moves after [`WAIT`], as a worker re-reading a failing cursor
/// would.
async fn idle(counter: &Sender<usize>) -> usize {
	timeout(WAIT, settled(counter))
		.await
		.expect("the worker goes idle in time")
}

/// Waits for a hook's count to hold for one whole [`QUIET`] wait, returning it.
async fn settled(counter: &Sender<usize>) -> usize {
	let count = *counter.borrow();

	sleep(QUIET).await;

	if *counter.borrow() == count {
		return count;
	}

	Box::pin(settled(counter)).await // recursion cycle
}

/// Waits for a hook's count to reach `count`.
///
/// # Panics
///
/// When it does not within [`WAIT`].
async fn reached(counter: &Sender<usize>, count: usize) {
	let mut counter = counter.subscribe();
	let reached = counter.wait_for(|&reached| reached >= count);

	timeout(WAIT, reached)
		.await
		.expect("the count is reached in time")
		.expect("the hooks outlive the wait");
}

async fn parked(services: &Services) -> Result<Vec<ParkedRow>> {
	services.db["roomeffectpdu_parked"]
		.raw_stream()
		.map_ok(|(key, parked)| {
			let (due, attempts, _) = unpark(parked);

			(decode(key).1, due, attempts)
		})
		.try_collect()
		.await
}

async fn memory_usage(services: &Services) -> String {
	let mut usage = String::new();

	services
		.obligations
		.memory_usage(&mut usage)
		.await
		.expect("the report is written");

	usage
}

fn room_at(shortroomid: u64) -> OwnedRoomId {
	RoomId::parse(format!("!r{shortroomid}:localhost")).expect("a valid room id")
}

fn count(counter: &AtomicU64) -> u64 { counter.load(Ordering::Relaxed) }
