use std::{
	collections::HashSet,
	iter::{repeat_n, repeat_with},
	pin::pin,
	sync::atomic::Ordering,
	task::{Poll, Waker},
	time::Duration,
};

use futures::{
	FutureExt, TryFutureExt, TryStreamExt,
	future::{join, pending},
};
use ruma::{EventId, OwnedEventId, RoomId, room_id};
use tokio::{task::yield_now, time::timeout};
use tuwunel_core::{Err, Result, config::Figment, utils::TryReadyExt};
use tuwunel_matrix::pdu::{PduCount, RawPduId};

use super::{
	super::{
		HINTS, Staging,
		key::{Effect, Lane, decode, encode, lane, tag},
		runner::Outcome,
	},
	Exit, backfilled, normal, present, seed_event,
};
use crate::{
	Service as _, Services,
	globals::Permit,
	test_utils::{fixture, pdu_id, phased_fixture, poll_once, released_after},
};

/// How long a test waits for the worker before failing.
pub(super) const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn runs_each_record_once_in_key_order() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let two = room_id!("!two:localhost");
	let oldest = backfilled(1, negated(retired(services)));
	let older = pdu_id(retired(services));
	let newer = pdu_id(retired(services));
	let other = normal(2, retired(services));

	let runs = with_worker(services, async {
		for id in [newer, older, oldest] {
			seed_record(services, one, id);
		}

		seed_record(services, two, other);
		ran(services, 4).await
	})
	.await;

	let lane_one: Vec<_> = runs
		.iter()
		.copied()
		.filter(|id| id.shortroomid().eq(&1_u64.to_be_bytes()))
		.collect();

	assert_eq!(lane_one, [oldest, older, newer], "a lane runs in key order, hints reversed");
	assert!(runs.contains(&other), "another room's lane runs beside it");
	assert_eq!(runs_now(services).len(), 4, "each record runs once");
	assert!(outstanding(services).await?.is_empty(), "every record is gone");

	Ok(())
}

#[tokio::test]
async fn crash_before_commit_runs_again() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		seed_record(services, room_id!("!one:localhost"), pdu_id(retired(services)));
		return crash_at(services, Exit::Before).await;
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 1, "the record outlives a crash before its commit");

	let runs = with_worker(services, ran(services, 1)).await;

	assert_eq!(runs, records, "it runs again");
	assert!(outstanding(services).await?.is_empty(), "and is gone");

	Ok(())
}

#[tokio::test]
async fn commit_is_flushed_before_its_action() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		seed_record(services, room_id!("!one:localhost"), pdu_id(retired(services)));

		let _cork = services.db.cork();

		return crash_at(services, Exit::After(1)).await;
	}

	assert!(
		outstanding(services).await?.is_empty(),
		"a commit survives a crash right after it, though another holds a cork"
	);

	Ok(())
}

#[tokio::test]
async fn drain_goes_back_for_a_record_behind_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let behind = pdu_id(retired(services));
	let ahead = pdu_id(retired(services));
	let park = services.obligations.hooks.park.lock().await;

	let runs = with_worker(services, async {
		seed_record(services, one, ahead);
		reached_park(services).await;
		seed_record(services, one, behind);

		// Give the worker a chance to take the hint while its drain is parked.
		yield_now().await;
		drop(park);
		ran(services, 2).await
	})
	.await;

	assert_eq!(runs, [ahead, behind], "the drain goes back for the record behind it");

	Ok(())
}

#[tokio::test]
async fn hint_waiting_as_its_step_ends_sends_the_drain_back() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let behind = pdu_id(retired(services));
	let parked = pdu_id(retired(services));
	let ahead = pdu_id(retired(services));
	let park = services.obligations.hooks.park.lock().await;

	let runs = with_worker(services, async {
		seed_record(services, one, parked);
		seed_record(services, one, ahead);
		reached_park(services).await;

		// No yield between them, so the hint still waits as the step goes on.
		seed_record(services, one, behind);
		drop(park);
		ran(services, 3).await
	})
	.await;

	assert_eq!(runs, [parked, behind, ahead], "the next step goes back for the record behind");

	Ok(())
}

#[tokio::test]
async fn pending_count_holds_only_its_own_lane() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let two = room_id!("!two:localhost");
	let held = services.globals.next_count();
	let committing = pdu_id(*held);
	let other = normal(2, retired(services));
	let behind = pdu_id(retired(services));
	let committing_key = encode(&committing, tag::PROBE);
	let lane = lane(&committing_key);

	let runs = with_worker(services, async {
		seed_record(services, two, other);

		assert_eq!(ran(services, 1).await, [other], "a pending count elsewhere holds nothing");

		let staging = commit_record(services, one, Some(held), committing);

		seed_record(services, one, behind);

		let (_, outcome) = services.obligations.step(lane, lane.head()).await;

		assert_eq!(
			outcome,
			Outcome::Ended(committing_key),
			"its own pending count ends the pass"
		);

		assert_eq!(runs_now(services), [other], "nothing behind it runs");

		drop(staging);
		ran(services, 3).await
	})
	.await;

	assert_eq!(runs, [other, committing, behind], "the lane runs once its count retires");

	Ok(())
}

#[tokio::test]
async fn full_channel_asks_for_a_rescan() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let first = normal(2, retired(services));
	let lost = pdu_id(retired(services));
	let idle = Lane { shortroomid: 9, tag: tag::PROBE }.head();

	seed_record(services, room_id!("!two:localhost"), first);

	let runs = with_worker(services, async {
		// Once a record the startup scan found has run, the scan is over.
		ran(services, 1).await;

		repeat_n(idle, HINTS).for_each(|hint| services.obligations.hint(hint));
		seed_record(services, room_id!("!one:localhost"), lost);
		ran(services, 2).await
	})
	.await;

	assert_eq!(runs, [first, lost], "a rescan finds the record whose hint was lost");

	Ok(())
}

#[tokio::test]
async fn full_channel_emptied_before_the_flag_keeps_the_hint() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let obligations = &fixture.services.obligations;
	let (_, receiver) = &obligations.hints;
	let idle = Lane { shortroomid: 9, tag: tag::PROBE }.head();
	let hinted = encode(&pdu_id(retired(&fixture.services)), tag::PROBE);

	repeat_n(idle, HINTS).for_each(|hint| obligations.hint(hint));
	obligations
		.hooks
		.empty_when_full
		.store(true, Ordering::Relaxed);

	obligations.hint(hinted.clone());

	assert!(obligations.rescan.load(Ordering::Acquire), "a full channel asks for a rescan");
	assert!(
		receiver.drain().eq([hinted]),
		"and a worker that emptied it first still gets the hint"
	);

	Ok(())
}

#[tokio::test]
async fn restart_resumes_a_backlog() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		(0..4).for_each(|_| {
			seed_record(services, room_id!("!one:localhost"), pdu_id(retired(services)));
		});

		return crash_at(services, Exit::After(2)).await;
	}

	let backlog = outstanding(services).await?;

	assert_eq!(backlog.len(), 2, "two records ran before the crash");

	let runs = with_worker(services, ran(services, 2)).await;

	assert_eq!(runs, backlog, "the rest run after the restart, in order");

	Ok(())
}

#[tokio::test]
async fn restart_scans_from_the_head() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let two = room_id!("!two:localhost");

	if phase == 0 {
		seed_record(services, two, normal(2, retired(services)));
		with_worker(services, ran(services, 1)).await;

		// The worker has stopped, so these records' hints are lost.
		seed_record(services, one, pdu_id(retired(services)));
		seed_record(services, two, backfilled(2, negated(retired(services))));

		return Ok(());
	}

	let records = outstanding(services).await?;

	assert_eq!(records.len(), 2, "a lower room's record and an older backfill wait");

	let runs = with_worker(services, ran(services, 2)).await;

	assert!(records.iter().all(|id| runs.contains(id)), "the restart's scan finds both");

	Ok(())
}

#[tokio::test]
async fn append_failing_or_cancelled_after_commit_still_wakes() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let first = services.globals.next_count();
	let second = services.globals.next_count();
	let failed = pdu_id(*first);
	let cancelled = pdu_id(*second);
	let scanned = normal(2, retired(services));

	seed_record(services, room_id!("!two:localhost"), scanned);

	let runs = with_worker(services, async {
		// The startup scan is past room one once room two's record has run, so
		// only their hints can find the records below.
		ran(services, 1).await;

		append_then_fail(services, one, first, failed).expect_err("the append fails");

		let waiting = append_then_wait(services, one, second, cancelled);

		assert!(poll_and_drop(waiting).is_pending(), "the append waits after its commit");
		ran(services, 3).await
	})
	.await;

	assert_eq!(runs, [scanned, failed, cancelled], "both run, woken by their hints alone");
	assert_eq!(
		services
			.obligations
			.hooks
			.early
			.load(Ordering::Relaxed),
		0,
		"each hint follows its count's retirement"
	);

	Ok(())
}

#[tokio::test]
async fn run_waits_for_its_event_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let records = &services.db["roomeffectpdu_obligation"];
	let id = pdu_id(retired(services));
	let key = encode(&id, tag::PROBE);
	let lane = lane(&key);

	seed_record(services, room_id!("!one:localhost"), id);

	let lock = services
		.timeline
		.mutex_event
		.lock(&event_at(id))
		.await;

	let meanwhile = async {
		assert!(present(records, &key).await, "the run waits for its event's lock");
		assert!(runs_now(services).is_empty(), "and has not committed");
	};

	let step = services.obligations.step(lane, lane.head());
	let (_, outcome) = released_after(lock, meanwhile, step).await;

	assert_eq!(outcome, Outcome::Handled(key), "it runs once the lock is free");
	assert_eq!(runs_now(services), [id], "once");

	Ok(())
}

#[tokio::test]
async fn parked_run_finds_its_work_taken() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let records = &services.db["roomeffectpdu_obligation"];
	let one = room_id!("!one:localhost");
	let purged = pdu_id(retired(services));
	let until = PduCount::Normal(retired(services));

	let (outcome, ()) = parked_step(services, one, purged, async {
		let purge = services.timeline.purge_history(one, until, true);

		// size firewall
		let count = Box::pin(purge).await.expect("the purge runs");

		assert_eq!(count, 1, "the purge takes the event");
	})
	.await;

	assert_eq!(outcome, Outcome::Handled(encode(&purged, tag::PROBE)), "a purge did the work");

	let done = pdu_id(retired(services));
	let done_key = encode(&done, tag::PROBE);
	let (outcome, ()) = parked_step(services, one, done, async {
		records.remove(&done_key);
	})
	.await;

	assert_eq!(outcome, Outcome::Handled(done_key), "another runner did the work");

	let unrowed = pdu_id(retired(services));
	let unrowed_key = encode(&unrowed, tag::PROBE);
	let (outcome, ()) = parked_step(services, one, unrowed, async {
		services.db["pduid_pdu"].remove(&unrowed);
	})
	.await;

	assert_eq!(outcome, Outcome::Handled(unrowed_key.clone()), "an event gone meanwhile");
	assert!(!present(records, &unrowed_key).await, "takes its record");
	assert!(runs_now(services).is_empty(), "no parked run commits");
	assert!(outstanding(services).await?.is_empty(), "every record is gone");

	Ok(())
}

#[tokio::test]
async fn parked_run_meets_room_deletion_and_rejoin() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let old = pdu_id(retired(services));

	let (outcome, rejoined) = parked_step(services, one, old, async {
		let state_lock = services.state.mutex.lock(one).await;
		let delete = services
			.delete
			.delete_room(one, false, state_lock);

		// size firewall
		Box::pin(delete)
			.await
			.expect("the room is deleted");

		let shortroomid = services
			.short
			.get_or_create_shortroomid(one)
			.await
			.expect("short room ID");

		let rejoined = normal(shortroomid, retired(services));

		seed_record(services, one, rejoined);
		rejoined
	})
	.await;

	assert_eq!(outcome, Outcome::Handled(encode(&old, tag::PROBE)), "the deletion did the work");
	assert!(runs_now(services).is_empty(), "nothing runs");
	assert_eq!(outstanding(services).await?, [rejoined], "the new generation is untouched");

	Ok(())
}

#[tokio::test]
async fn hints_rescan_and_teardown_together() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let one = room_id!("!one:localhost");
	let two = room_id!("!two:localhost");
	let ones: Vec<_> = repeat_with(|| pdu_id(retired(services)))
		.take(20)
		.collect();

	let twos: Vec<_> = repeat_with(|| normal(2, retired(services)))
		.take(20)
		.collect();

	let runs = with_worker(services, async {
		for &id in &ones {
			seed_record(services, one, id);
		}

		for &id in &twos {
			seed_record(services, two, id);
		}

		services
			.obligations
			.rescan
			.store(true, Ordering::Release);

		let state_lock = services.state.mutex.lock(one).await;

		services
			.delete
			.delete_room(one, false, state_lock)
			.boxed() // size firewall
			.await
			.expect("the room is deleted");

		ran_until(services, |runs| twos.iter().all(|id| runs.contains(id))).await
	})
	.await;

	let unique: HashSet<_> = runs.iter().collect();

	assert_eq!(unique.len(), runs.len(), "no record runs twice");
	assert!(outstanding(services).await?.is_empty(), "each ran or went with its room");

	Ok(())
}

#[tokio::test]
async fn read_only_worker_returns_at_once() -> Result {
	let read_only = Figment::new()
		.merge(("rocksdb.read_only", true))
		.merge(("database_migrations", false));

	let config = |phase| if phase == 0 { Figment::new() } else { read_only };
	let Some((phase, fixture)) = phased_fixture(2, config).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		seed_record(services, room_id!("!one:localhost"), pdu_id(retired(services)));

		return services.db.engine.sync();
	}

	assert!(services.db.is_read_only(), "the second phase opens read-only");

	timeout(WAIT, services.obligations.clone().worker())
		.await
		.expect("the worker returns at once")?;

	assert_eq!(outstanding(services).await?.len(), 1, "and runs nothing");

	Ok(())
}

/// Stores a message at `id` in `room` and commits a probe's record for it.
///
/// Its staging drops before the helper returns, so the record's hint is
/// already sent.
pub(super) fn seed_record(services: &Services, room: &RoomId, id: RawPduId) {
	drop(commit_record(services, room, None, id));
}

/// Commits a probe's record for a message stored at `id` in `room`, as an
/// append would.
///
/// The returned staging holds `permit` and the record's hint, so the test
/// decides when the count retires and the hint is sent.
fn commit_record<'a>(
	services: &'a Services,
	room: &RoomId,
	permit: Option<Permit>,
	id: RawPduId,
) -> Staging<'a> {
	let mut txn = services.db.txn();
	let mut staging = services.obligations.staging(permit);

	seed_event(services, room, &event_at(id), id).expect("the event is stored");
	staging.stage(&mut txn, &id, Effect::Probe, &[]);
	txn.execute();
	staging
}

/// Fails the way an append does after its commit.
///
/// Its staging drops as the error returns, retiring the count and sending the
/// hint.
fn append_then_fail(services: &Services, room: &RoomId, permit: Permit, id: RawPduId) -> Result {
	let _staging = commit_record(services, room, Some(permit), id);

	Err!("the append failed after its commit")
}

/// Waits after its commit until it is dropped, as a cancelled append does.
///
/// Dropping the future drops its staging, which retires the count and sends
/// the hint.
async fn append_then_wait(services: &Services, room: &RoomId, permit: Permit, id: RawPduId) {
	let _staging = commit_record(services, room, Some(permit), id);

	pending::<()>().await;
}

pub(super) fn event_at(id: RawPduId) -> OwnedEventId {
	let room = u64::from_be_bytes(id.shortroomid());
	let count = id.pdu_count();

	EventId::parse(format!("$r{room}c{count}:localhost")).expect("a valid event id")
}

pub(super) fn retired(services: &Services) -> u64 { *services.globals.next_count() }

fn negated(count: u64) -> i64 {
	i64::try_from(count)
		.expect("a test's count fits")
		.saturating_neg()
}

pub(super) async fn outstanding(services: &Services) -> Result<Vec<RawPduId>> {
	services.db["roomeffectpdu_obligation"]
		.raw_keys()
		.map_ok(|key| decode(key).1)
		.try_collect()
		.await
}

/// The events whose records of the effect tagged `tag` are outstanding, in
/// key order.
///
/// An event can leave records of several effects, so a test asserting one
/// effect's records reads them apart from the rest.
pub(super) async fn outstanding_of(services: &Services, tag: u8) -> Result<Vec<RawPduId>> {
	services.db["roomeffectpdu_obligation"]
		.raw_keys()
		.ready_try_filter_map(|key| Ok((lane(key).tag == tag).then(|| decode(key).1)))
		.try_collect()
		.await
}

/// Waits for a run to reach the park hook.
///
/// # Panics
///
/// When none does within [`WAIT`].
pub(super) async fn reached_park(services: &Services) {
	timeout(WAIT, services.obligations.hooks.parked.notified())
		.await
		.expect("a run reaches the park in time");
}

/// Waits for a run to park under its locks, before its commit.
///
/// A test holding the commit lock can then inspect what the run has written
/// and woken before it lets the run commit.
///
/// # Panics
///
/// When none does within [`WAIT`].
pub(super) async fn reached_commit(services: &Services) {
	timeout(WAIT, services.obligations.hooks.committing.notified())
		.await
		.expect("a run reaches its commit in time");
}

pub(super) fn runs_now(services: &Services) -> Vec<RawPduId> {
	services.obligations.hooks.runs.borrow().to_vec()
}

pub(super) async fn ran(services: &Services, count: usize) -> Vec<RawPduId> {
	ran_until(services, |runs| runs.len() >= count).await
}

/// Waits until the committed runs satisfy `done`, returning their events.
///
/// `done` sees every run the worker has committed, so runs committed before the
/// call can satisfy it at once.
///
/// # Panics
///
/// When they do not within [`WAIT`].
pub(super) async fn ran_until<Done>(services: &Services, done: Done) -> Vec<RawPduId>
where
	Done: FnMut(&Vec<RawPduId>) -> bool,
{
	let mut runs = services.obligations.hooks.runs.subscribe();
	let runs = runs.wait_for(done).map_ok(|runs| runs.to_vec());

	timeout(WAIT, runs)
		.await
		.expect("the runs commit in time")
		.expect("the hooks outlive the wait")
}

/// Runs `body` beside the worker, then stops the worker.
pub(super) async fn with_worker<Body: Future>(services: &Services, body: Body) -> Body::Output {
	let worker = services.obligations.clone().worker();
	let body = async {
		let output = body.await;

		services.obligations.interrupt().await;
		output
	};

	let (stopped, output) = join(worker, body).await;

	stopped.expect("the worker stops cleanly");
	output
}

/// Runs the worker until a run exits the process at `exit`.
///
/// # Panics
///
/// When no run exits in time.
pub(super) async fn crash_at(services: &Services, at: Exit) -> Result {
	services
		.obligations
		.hooks
		.exit
		.set(at)
		.expect("one exit per test");

	timeout(WAIT, with_worker(services, pending::<()>()))
		.await
		.ok();

	panic!("a run exits the process first");
}

/// Steps the lane of a fresh record at `id` as [`step_parked`] steps any.
///
/// The record asks for the probe, whose run does nothing but commit.
async fn parked_step<Meanwhile: Future>(
	services: &Services,
	room: &RoomId,
	id: RawPduId,
	meanwhile: Meanwhile,
) -> (Outcome, Meanwhile::Output) {
	seed_record(services, room, id);
	step_parked(services, lane(&encode(&id, tag::PROBE)), meanwhile).await
}

/// Steps `lane` from its head, its run parked before its locks while
/// `meanwhile` runs.
///
/// `meanwhile` starts once the step reports it is parked, and the step goes on
/// once `meanwhile` completes.
pub(super) async fn step_parked<Meanwhile: Future>(
	services: &Services,
	lane: Lane,
	meanwhile: Meanwhile,
) -> (Outcome, Meanwhile::Output) {
	let park = services.obligations.hooks.park.lock().await;
	let meanwhile = async {
		reached_park(services).await;

		let output = meanwhile.await;

		drop(park);
		output
	};

	let step = services.obligations.step(lane, lane.head());
	let ((_, outcome), output) = join(step, meanwhile).await;

	(outcome, output)
}

/// Polls a future once and drops it, as a caller that cancels it does.
fn poll_and_drop<F: Future>(future: F) -> Poll<F::Output> {
	poll_once(pin!(future), Waker::noop())
}
