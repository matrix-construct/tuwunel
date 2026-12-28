//! Checks how backfill picks each request after the first.
//!
//! The first move off the oldest event is not counted, also after a prepend,
//! and a frontier seed is asked of every candidate. Every branch of a withheld
//! fork is asked before the call ends while the budget allows, and a frontier
//! seed that cannot progress hands the call back to the oldest event's
//! candidates first. A deferred event ends both its batch and the call, and a
//! response is ingested newest first with the create event last. A refusal
//! marks only an event outside the timeline of the room generation it was
//! checked in, and a failed read under its guards marks nothing.

mod create_event;
mod servers;

use ruma::{EventId, OwnedEventId, ServerName, event_id, room_id, server_name};
use serde_json::{Value, json, value::to_raw_value};
use tuwunel_core::{Result, config::Figment};

use super::{Attempt, Backfilled, Batch, Candidates, Seed, ingestion_order, retry, tally, walks};
use crate::{
	rooms::timeline::Service as Timeline,
	test_utils::{Fault, alice, failed_read, fixture, invite_only, send},
};

#[test]
fn the_first_move_off_the_oldest_event_is_not_counted() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let (oldest, seed) = (event_id!("$oldest"), event_id!("$withheld"));
	let before = attempt(Seed::Oldest, &[origin, other], &[], 3);

	assert_eq!(
		retry(before, &empty(origin), oldest, &frontier(&[oldest, seed])),
		Some(attempt(branch(seed), &[other], &[seed], 3))
	);
}

#[test]
fn an_unmoved_oldest_seed_drops_the_origin_and_counts() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let oldest = event_id!("$oldest");
	let before = || attempt(Seed::Oldest, &[origin, other], &[], 3);
	let walked = frontier(&[oldest]);

	assert_eq!(
		retry(before(), &empty(origin), oldest, &walked),
		Some(attempt(Seed::Oldest, &[other], &[], 2))
	);

	assert_eq!(retry(before(), &Batch::Unanswered, oldest, &walked), None);
	assert_eq!(retry(before(), &Batch::Prepended, oldest, &walked), None);

	let alone = attempt(Seed::Oldest, &[origin], &[], 3);

	assert_eq!(retry(alone, &empty(origin), oldest, &walked), None);

	let last = attempt(Seed::Oldest, &[origin, other], &[], 1);

	assert_eq!(retry(last, &empty(origin), oldest, &walked), None);
}

#[test]
fn a_prepend_from_the_oldest_event_still_asks_a_withheld_branch() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let (oldest, right) = (event_id!("$oldest"), event_id!("$right"));
	let before = || attempt(Seed::Oldest, &[origin, other], &[], 3);

	assert_eq!(
		retry(before(), &Batch::Prepended, oldest, &frontier(&[right])),
		Some(attempt(branch(right), &[], &[right], 3))
	);

	assert_eq!(retry(before(), &Batch::Prepended, oldest, &frontier(&[oldest])), None);

	let done = attempt(branch(right), &[], &[right], 3);

	assert_eq!(retry(done, &Batch::Prepended, oldest, &frontier(&[oldest, right])), None);
}

#[test]
fn a_prepend_leaves_no_branch_of_a_withheld_fork_unasked() {
	let other = server_name!("other.example");
	let (oldest, left, right) = (event_id!("$oldest"), event_id!("$left"), event_id!("$right"));
	let before = attempt(branch(left), &[other], &[left], 3);
	let fork = frontier(&[left, right]);
	let after = attempt(branch(right), &[other], &[left, right], 2);

	assert_eq!(retry(before, &Batch::Prepended, oldest, &fork), Some(after));

	let done = || attempt(branch(right), &[other], &[left, right], 2);

	assert_eq!(retry(done(), &Batch::Prepended, oldest, &fork), None);
	assert_eq!(
		retry(done(), &Batch::Prepended, oldest, &frontier(&[oldest, left, right])),
		Some(attempt(Seed::Fallback, &[other], &[left, right], 1))
	);
}

#[test]
fn a_withheld_seed_that_progressed_moves_on_and_counts() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let (oldest, seed, deeper) =
		(event_id!("$oldest"), event_id!("$withheld"), event_id!("$deeper"));

	let before = || attempt(branch(seed), &[other], &[seed], 3);
	let moved = frontier(&[deeper]);

	assert_eq!(
		retry(before(), &empty(origin), oldest, &moved),
		Some(attempt(branch(deeper), &[other], &[seed, deeper], 2))
	);

	let last = attempt(branch(seed), &[other], &[seed], 1);

	assert_eq!(retry(last, &empty(origin), oldest, &moved), None);
}

#[test]
fn a_withheld_seed_without_progress_returns_to_the_oldest_event() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let (oldest, seed, sibling) =
		(event_id!("$oldest"), event_id!("$withheld"), event_id!("$sibling"));

	let before = || attempt(branch(seed), &[other], &[seed], 3);
	let fork = frontier(&[seed, sibling]);
	let fallback = Some(attempt(Seed::Fallback, &[other], &[seed], 2));

	assert_eq!(retry(before(), &Batch::Unanswered, oldest, &fork), fallback);
	assert_eq!(retry(before(), &empty(origin), oldest, &fork), fallback);

	let unanchored = || attempt(branch(seed), &[], &[seed], 3);

	assert_eq!(
		retry(unanchored(), &Batch::Unanswered, oldest, &fork),
		Some(attempt(branch(sibling), &[], &[seed, sibling], 2))
	);

	assert_eq!(retry(unanchored(), &empty(origin), oldest, &frontier(&[seed])), None);
}

#[test]
fn the_oldest_events_candidates_come_before_a_later_branch() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let (oldest, seed, sibling) =
		(event_id!("$oldest"), event_id!("$withheld"), event_id!("$sibling"));

	let fork = frontier(&[oldest, seed, sibling]);
	let fallback = |anchor: &[&ServerName]| attempt(Seed::Fallback, anchor, &[seed], 3);
	let next = Some(attempt(branch(sibling), &[], &[seed, sibling], 2));

	assert_eq!(
		retry(fallback(&[origin, other]), &empty(origin), oldest, &fork),
		Some(attempt(Seed::Fallback, &[other], &[seed], 2))
	);

	assert_eq!(retry(fallback(&[origin]), &empty(origin), oldest, &fork), next);
	assert_eq!(retry(fallback(&[origin, other]), &Batch::Prepended, oldest, &fork), next);
	assert_eq!(retry(fallback(&[origin, other]), &Batch::Unanswered, oldest, &fork), next);

	let spent = frontier(&[oldest, seed]);

	assert_eq!(retry(fallback(&[origin, other]), &Batch::Prepended, oldest, &spent), None);
	assert_eq!(retry(fallback(&[origin]), &empty(origin), oldest, &spent), None);
}

#[test]
fn the_oldest_event_keeps_its_retries_when_the_walk_starts_above_it() {
	let (origin, other, third) = (
		server_name!("origin.example"),
		server_name!("other.example"),
		server_name!("third.example"),
	);

	let (oldest, edge) = (event_id!("$oldest"), event_id!("$edge"));
	let walked = frontier(&[edge]);
	let first = attempt(Seed::Oldest, &[origin, other, third], &[], 3);
	let moved = || attempt(branch(edge), &[other, third], &[edge], 3);
	let fallback =
		|anchor: &[&ServerName], remaining| attempt(Seed::Fallback, anchor, &[edge], remaining);

	assert_eq!(retry(first, &empty(origin), oldest, &walked), Some(moved()));

	let unmoved = retry(moved(), &empty(origin), oldest, &walked);

	assert_eq!(unmoved, Some(fallback(&[other, third], 2)));

	let retried = retry(fallback(&[other, third], 2), &empty(other), oldest, &walked);

	assert_eq!(retried, Some(fallback(&[third], 1)));
}

#[test]
fn the_walk_runs_only_while_a_request_can_follow() {
	let origin = server_name!("origin.example");
	let seed = event_id!("$withheld");

	assert!(walks(&attempt(Seed::Oldest, &[origin], &[], 1), &empty(origin)));
	assert!(walks(&attempt(Seed::Oldest, &[origin], &[], 3), &Batch::Prepended));
	assert!(!walks(&attempt(Seed::Oldest, &[origin], &[], 3), &Batch::Unanswered));
	assert!(walks(&attempt(branch(seed), &[], &[seed], 2), &Batch::Prepended));
	assert!(!walks(&attempt(branch(seed), &[], &[seed], 1), &Batch::Unanswered));
	assert!(!walks(&attempt(Seed::Fallback, &[origin], &[seed], 1), &empty(origin)));
}

#[test]
fn a_deferred_event_ends_the_call() {
	let (origin, other) = (server_name!("origin.example"), server_name!("other.example"));
	let (oldest, seed, sibling) =
		(event_id!("$oldest"), event_id!("$withheld"), event_id!("$sibling"));

	let fork = frontier(&[oldest, seed, sibling]);

	for (before, prepended) in [
		(attempt(Seed::Oldest, &[origin, other], &[], 3), false),
		(attempt(Seed::Oldest, &[origin, other], &[], 3), true),
		(attempt(branch(seed), &[other], &[seed], 3), true),
		(attempt(Seed::Fallback, &[origin, other], &[seed], 3), false),
	] {
		let deferred = Batch::Deferred { prepended };

		assert!(!walks(&before, &deferred), "walked after {before:?}");
		assert_eq!(retry(before, &deferred, oldest, &fork), None);
	}
}

#[test]
fn ingestion_stops_at_the_first_deferred_event() {
	let (prepended, skipped, deferred) =
		(Backfilled::Prepended, Backfilled::Skipped, Backfilled::Deferred);

	let ingested = |outcomes: &[Backfilled]| outcomes.iter().copied().try_fold(0, tally);

	assert_eq!(ingested(&[prepended, skipped, prepended]), Ok(2));
	assert_eq!(ingested(&[prepended, skipped, deferred, prepended]), Err(1));
	assert_eq!(ingested(&[deferred, prepended]), Err(0));
}

/// A refusal marks an event outside the timeline of the room generation it was
/// checked in, and no other.
///
/// A room deleted and joined again while the policy server was asked has a
/// newer short id, and an event a local send placed meanwhile stays unmarked.
#[tokio::test]
async fn a_refusal_marks_only_an_unplaced_event_of_its_room_generation() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (timeline, metadata) = (&services.timeline, &services.pdu_metadata);
	let room = room_id!("!refusal:localhost");
	let (refused, gone) = (event_id!("$refused:localhost"), room_id!("!gone:localhost"));
	let content = json!({ "msgtype": "m.text", "body": "placed" });
	let creator = alice();
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let placed = send(services, room, creator, content, &state_lock).await?;

	drop(state_lock);

	let checked = services.short.get_shortroomid(room).await?;
	let newer = checked.saturating_add(1);

	timeline
		.mark_refused(room, refused, newer)
		.await?;

	let marked_newer = metadata.is_event_soft_failed(refused).await?;

	timeline
		.mark_refused(room, refused, checked)
		.await?;

	let marked_checked = metadata.is_event_soft_failed(refused).await?;

	timeline
		.mark_refused(room, &placed, checked)
		.await?;

	let marked_placed = metadata.is_event_soft_failed(&placed).await?;
	let deleted = event_id!("$deleted:localhost");

	timeline
		.mark_refused(gone, deleted, checked)
		.await?;

	let marked_deleted = metadata.is_event_soft_failed(deleted).await?;

	assert!(!marked_newer, "a recreated room's refusal marks nothing");
	assert!(marked_checked, "the checked room's marks the unplaced event");
	assert!(!marked_placed, "and never a placed one");
	assert!(!marked_deleted, "nor one whose room has no short id left");

	Ok(())
}

/// A refusal whose event's placement cannot be read under its guards fails with
/// the read's error and marks nothing.
#[tokio::test]
async fn a_refusal_over_an_unreadable_placement_fails_and_marks_nothing() -> Result {
	assert_refusal_fails_over(|timeline| &timeline.backfill_placement).await
}

/// A refusal whose room's short id cannot be read under its guards fails with
/// the read's error and marks nothing.
///
/// Before, the failure read as a deleted room and the refusal went unmarked
/// without an error.
#[tokio::test]
async fn a_refusal_over_an_unreadable_short_id_fails_and_marks_nothing() -> Result {
	assert_refusal_fails_over(|timeline| &timeline.backfill_generation).await
}

async fn assert_refusal_fails_over(fault: fn(&Timeline) -> &Fault) -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unreadable:localhost");
	let refused = event_id!("$unreadable:localhost");
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice(), &state_lock).await?;
	drop(state_lock);

	let checked = services.short.get_shortroomid(room).await?;

	fault(&services.timeline).fail();

	let error = services
		.timeline
		.mark_refused(room, refused, checked)
		.await
		.expect_err("the failed read must fail the refusal");

	let marked = services
		.pdu_metadata
		.is_event_soft_failed(refused)
		.await?;

	assert_eq!(error.to_string(), failed_read().to_string(), "the read's error");
	assert!(!marked, "and no marker");

	Ok(())
}

#[test]
fn a_response_is_ingested_newest_first_with_the_create_event_last() {
	let pdu = |id: &str, kind: &str, depth: u64| json!({ "event_id": id, "type": kind, "depth": depth });
	let message = |id: &str, depth| pdu(id, "m.room.message", depth);
	let create = pdu("$create", "m.room.create", 1);

	let skeptic = [message("$oldest", 5), create.clone(), message("$deferred", 3)];
	let fallback = [message("$deferred", 3), create.clone()];
	let low_claim = [create, message("$low", 0)];
	let unreadable = [message("$tie", 3), message("$second", 3), json!({ "event_id": "$bad" })];

	assert_eq!(order_of(&skeptic), ["$oldest", "$deferred", "$create"]);
	assert_eq!(order_of(&fallback), ["$deferred", "$create"]);
	assert_eq!(order_of(&low_claim), ["$low", "$create"]);
	assert_eq!(order_of(&unreadable), ["$bad", "$tie", "$second"]);
}

fn order_of(pdus: &[Value]) -> Vec<String> {
	let pdus = pdus
		.iter()
		.map(|pdu| to_raw_value(pdu).expect("a test event serializes"))
		.collect();

	ingestion_order(pdus)
		.map(|pdu| {
			let pdu: Value = serde_json::from_str(pdu.get()).expect("a test event parses");

			pdu["event_id"]
				.as_str()
				.unwrap_or_default()
				.to_owned()
		})
		.collect()
}

fn attempt(seed: Seed, anchor: &[&ServerName], asked: &[&EventId], remaining: usize) -> Attempt {
	let asked = asked
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect();

	Attempt {
		seed,
		anchor: candidates(anchor),
		asked,
		remaining,
	}
}

fn branch(seed: &EventId) -> Seed { Seed::Frontier(seed.to_owned()) }

fn empty(origin: &ServerName) -> Batch { Batch::Empty(origin.to_owned()) }

fn frontier(event_ids: &[&EventId]) -> Vec<OwnedEventId> {
	event_ids
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect()
}

fn candidates(names: &[&ServerName]) -> Candidates {
	names
		.iter()
		.copied()
		.map(ToOwned::to_owned)
		.collect()
}
