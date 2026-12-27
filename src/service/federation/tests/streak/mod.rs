//! Tests which failures belong to one streak, and how long a failure counts.
//!
//! The pure cases fold rows at chosen instants. The service cases write rows
//! dated in the past, as the store keeps them beyond its `ttl`.

use std::{iter::successors, time::Duration};

use ruma::{OwnedServerName, ServerName};
use tuwunel_core::{Result, config::Figment, utils::time::now_secs};

use super::super::{
	Service,
	peer::{Classification, MAX_BACKOFF, ShouldAttempt, Streak, failure_row, fold_streak},
};
use crate::test_utils::fixture;

const WINDOW: u64 = 180;
const GRACE: u64 = 15;
const START: u64 = 1_700_000_000;
const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

/// A failure long after the last one gets the first tier again.
///
/// Nothing was asked of the peer in between, so the gap is no part of a streak.
#[test]
fn a_failure_after_a_long_silence_starts_a_new_streak() {
	let first = fail(None, Classification::Transient, START, GRACE);

	for silence in [2 * HOUR, 16 * DAY] {
		let secs = START + silence;
		let second = fail(Some(first), Classification::Transient, secs, GRACE);

		assert_eq!(second.oldest_bucket, secs / WINDOW, "{silence}s of silence joined");
		assert_eq!(delay(&second, GRACE), GRACE, "{silence}s of silence");
	}
}

/// A peer that fails every retry reaches the longest delay and stays there,
/// however late each retry comes.
///
/// The latest one follows a wake at twice the delay, five minutes to find the
/// server and a send that runs into its timeout.
#[test]
fn the_latest_possible_retry_keeps_the_streak() {
	for (class, grace) in [
		(Classification::Transient, GRACE),
		(Classification::Transient, 0),
		(Classification::Permanent, GRACE),
	] {
		let first = fail(None, class, START, grace);
		let latest =
			|streak: &Streak| streak.anchor_secs + 2 * delay(streak, grace) + 5 * 60 + WINDOW;

		let retried = successors(Some(first), |streak| {
			Some(fail(Some(*streak), Classification::Transient, latest(streak), grace))
		});

		let streaks: Vec<Streak> = retried.take(12).collect();

		for pair in streaks.windows(2) {
			let [last, next] = pair else { unreachable!("windows of two") };
			let late = fail(Some(*last), class, latest(last) + 1, grace);

			assert_eq!(next.oldest_bucket, first.oldest_bucket, "{class:?} {grace}");
			assert!(delay(next, grace) >= delay(last, grace), "{class:?} {grace}");
			assert_eq!(late.oldest_bucket, late.latest_bucket, "{class:?} {grace}");
		}

		let longest = streaks.last().map(|streak| delay(streak, grace));

		assert_eq!(longest, Some(MAX_BACKOFF.as_secs()), "{class:?} {grace}");
	}
}

/// A failure after a deadline the peer named continues the streak.
///
/// The peer was left alone on its own request, for longer than the curve asks.
#[test]
fn a_named_deadline_extends_the_streak() {
	let until = START + 10 * HOUR;
	let row = failure_row(Classification::Transient, START, Some(until));
	let first = fail(None, Classification::Transient, START, GRACE);
	let held = fold_streak(WINDOW, GRACE, Some(first), until / WINDOW + 1, &row);
	let second = fail(Some(held), Classification::Transient, until + 2 * WINDOW, GRACE);

	assert_eq!(second.oldest_bucket, first.oldest_bucket);
}

/// Rows written under another `sending.timeout` keep their place in time.
///
/// Their keys count buckets of another width. After a longer timeout an old row
/// sorts behind today's failure, and must not stand in for it; after a shorter
/// one the key of the streak's start is far too small.
#[test]
fn a_changed_timeout_leaves_failures_in_order() {
	let class = Classification::Transient;
	let key = |secs: u64, window: u64| secs / window;
	let row = |secs| failure_row(class, secs, None);
	let expired = START - 16 * DAY;
	let today = fold_streak(2 * WINDOW, GRACE, None, key(START, 2 * WINDOW), &row(START));
	let kept = fold_streak(2 * WINDOW, GRACE, Some(today), key(expired, WINDOW), &row(expired));

	assert!(key(expired, WINDOW) > key(START, 2 * WINDOW), "the old row sorts last");
	assert_eq!(kept.anchor_secs, START, "an old row stands in for the newest");
	assert_eq!(kept.oldest_bucket, today.oldest_bucket);

	let first = fold_streak(WINDOW, GRACE, None, key(START, 2 * WINDOW), &row(START));
	let second = fail(Some(first), class, START + 2 * WINDOW, GRACE);

	assert_eq!(second.latest_bucket - second.oldest_bucket, 2, "the streak spans two widths");
}

/// An expired row whose key sorts last hides no failure of today.
///
/// A shorter `sending.timeout` keyed it, so it is read after the newer row.
#[tokio::test]
async fn an_expired_row_of_a_shorter_timeout_hides_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let server: OwnedServerName = "resized.example".try_into()?;
	let shorter = federation.window_secs / 2;

	put_failure_under(shorter, federation, &server, 16 * DAY);
	federation.record_failure(&server, Classification::Permanent);

	let verdict = federation.should_attempt(&server).await;

	assert!(matches!(verdict, ShouldAttempt::No { .. }), "{verdict:?}");
	assert!(federation.peer_backoff(&server).await.is_some(), "today's failure is hidden");
	assert!(
		federation
			.peer_backoffs()
			.await
			.contains_key(&server),
		"the list hides it"
	);

	Ok(())
}

/// Names whose last failure is long past are not listed as failing peers.
///
/// A new failure of one starts at the first tier, and an administrator's reset
/// still finds its rows. A dead server tried once in two days stays listed.
#[tokio::test]
async fn an_expired_failure_is_neither_used_nor_listed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let federation = &fixture.services.federation;
	let gone: OwnedServerName = "gone.example".try_into()?;
	let dead: OwnedServerName = "dead.example".try_into()?;
	let reset: OwnedServerName = "reset.example".try_into()?;

	put_failure(federation, &gone, 16 * DAY);
	put_failure(federation, &reset, 16 * DAY);
	put_failure(federation, &dead, 47 * HOUR + 5 * 60);
	put_failure(federation, &dead, 47 * HOUR);

	let listed = federation.peer_backoffs().await;

	assert!(listed.keys().eq([&dead]), "{listed:?}");
	assert!(federation.peer_backoff(&gone).await.is_none(), "an expired failure is reported");

	let backoff = federation
		.peer_backoff(&dead)
		.await
		.expect("a recent failure is reported");

	assert!(backoff.delay_secs > federation.grace.as_secs(), "two failures are one streak");
	assert_eq!(listed[&dead].delay_secs, backoff.delay_secs, "the list reports another streak");

	federation.record_failure(&gone, Classification::Transient);

	let delay = federation
		.peer_backoff(&gone)
		.await
		.map(|backoff| Duration::from_secs(backoff.delay_secs));

	assert_eq!(delay, Some(federation.grace));
	assert!(federation.reset_peer(&reset).await, "a reset found no expired row");
	assert!(!federation.peer_has_failures(&reset).await, "a reset left an expired row");

	Ok(())
}

fn fail(state: Option<Streak>, class: Classification, secs: u64, grace: u64) -> Streak {
	fold_streak(WINDOW, grace, state, secs / WINDOW, &failure_row(class, secs, None))
}

fn delay(streak: &Streak, grace: u64) -> u64 {
	streak
		.backoff(streak.anchor_secs, WINDOW, grace)
		.delay_secs()
}

fn put_failure(federation: &Service, server: &ServerName, age_secs: u64) {
	put_failure_under(federation.window_secs, federation, server, age_secs);
}

/// Writes a failure's row as under a `sending.timeout` of `window_secs`.
fn put_failure_under(window_secs: u64, federation: &Service, server: &ServerName, age_secs: u64) {
	let secs = now_secs() - age_secs;
	let row = failure_row(Classification::Transient, secs, None);

	federation
		.statuses
		.put_raw((server, secs / window_secs), row);
}
