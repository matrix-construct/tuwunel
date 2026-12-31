//! Token-bucket tests at fixed instants.
//!
//! They cover the arithmetic of one bucket, and what a full table drops to make
//! room for a new key.

use std::time::{Duration, Instant};

use super::{Limit, TokenBucket, TokenBuckets};
use crate::Result;

const REFUSED: &str = "Too many.";

const ONE_IN_FIVE_SECONDS: Limit = Limit { rate: 0.2, burst: 5 };

#[test]
fn a_burst_is_refused_until_it_refills() {
	let table = TokenBuckets::<String>::default();
	let request = requests(&table, Limit { rate: 2.0, burst: 2 }, Instant::now());

	request("a", 0).expect("first of the burst");
	request("a", 0).expect("second of the burst");
	request("a", 0).expect_err("spent burst");
	request("a", 499).expect_err("not yet a whole token");
	request("a", 500).expect("one token refilled");
	request("a", 500).expect_err("and no more than one");
	request("a", 3_600_000).expect("first of a full bucket");
	request("a", 3_600_000).expect("second of a full bucket");
	request("a", 3_600_000).expect_err("a long rest earns no more than the burst");
}

fn requests<const CAP: usize>(
	table: &TokenBuckets<String, CAP>,
	limit: Limit,
	start: Instant,
) -> impl Fn(&str, u64) -> Result {
	move |key, millis| {
		let now = start
			.checked_add(Duration::from_millis(millis))
			.expect("test instant within range");

		table.check_at(key, || key.into(), limit, REFUSED, now)
	}
}

#[test]
fn a_refusal_names_the_wait_for_one_token() {
	let start = Instant::now();
	let refused_after = |seconds| {
		TokenBucket { last: start, tokens: 0.0 }
			.debit(ONE_IN_FIVE_SECONDS, start + Duration::from_secs(seconds))
			.expect_err("spent bucket should refuse")
	};

	assert_eq!(refused_after(0), Duration::from_secs(5));
	assert_eq!(refused_after(2), Duration::from_secs(3));

	let table = TokenBuckets::<String>::default();
	let request = requests(&table, Limit { rate: 0.5, burst: 1 }, start);

	request("a", 0).expect("first request");

	let refusal = request("a", 0).expect_err("spent bucket should refuse");

	assert_eq!(refusal.retry_after(), Some(Duration::from_secs(2)));
	assert!(refusal.message().contains(REFUSED), "{refusal}");
}

#[test]
fn a_late_request_does_not_turn_the_clock_back() {
	let table = TokenBuckets::<String>::default();
	let request = requests(&table, Limit { rate: 1.0, burst: 2 }, Instant::now());

	request("a", 1000).expect("first of the burst");
	request("a", 0).expect("second of the burst, timed before the first was served");
	request("a", 1000).expect_err("the second before the first has not refilled again");

	let now = Instant::now();
	let served = now + Duration::from_secs(1);
	let mut bucket = TokenBucket { last: served, tokens: 0.0 };

	bucket.credit(ONE_IN_FIVE_SECONDS, now);
	assert_eq!(bucket.last, served, "nor does a late refund");
}

#[test]
fn a_credit_returns_one_token_and_stops_at_the_burst() {
	let now = Instant::now();
	let mut bucket = TokenBucket { last: now, tokens: 3.0 };

	bucket.credit(ONE_IN_FIVE_SECONDS, now);
	assert!(!bucket.is_full(ONE_IN_FIVE_SECONDS, now), "four of five");

	bucket.credit(ONE_IN_FIVE_SECONDS, now);
	assert!(bucket.is_full(ONE_IN_FIVE_SECONDS, now), "five of five");

	bucket.credit(ONE_IN_FIVE_SECONDS, now);
	assert!(bucket.tokens <= 5.0, "a full bucket stores no more than the burst");
}

#[test]
fn a_full_table_drops_the_bucket_used_longest_ago() {
	let table = TokenBuckets::<String, 2>::default();
	let request = requests(&table, Limit { rate: 0.001, burst: 3 }, Instant::now());

	request("a", 0).expect("a");
	request("b", 1).expect("b");
	request("a", 2).expect("a again, so b is now the older");
	request("c", 3).expect("a new key is never refused");
	assert_eq!(keys(&table), ["a", "c"]);

	request("c", 4).expect("c again");
	assert_eq!(keys(&table), ["a", "c"], "a known key drops nothing");
}

fn keys<const CAP: usize>(table: &TokenBuckets<String, CAP>) -> Vec<String> {
	let mut keys: Vec<_> = table
		.buckets
		.lock()
		.expect("locked for reading")
		.keys()
		.cloned()
		.collect();

	keys.sort_unstable();
	keys
}

#[test]
fn a_full_table_drops_refilled_buckets_first() {
	let table = TokenBuckets::<String, 3>::default();
	let request = requests(&table, Limit { rate: 1.0, burst: 2 }, Instant::now());

	request("spent", 0).expect("first");
	request("spent", 0).expect("second");
	request("rested", 1).expect("first");
	request("rested too", 2).expect("first");
	request("new", 1500).expect("a new key is never refused");

	assert_eq!(keys(&table), ["new", "spent"], "the oldest is still limiting, so it stays");
}

#[test]
fn a_known_key_builds_no_owned_key() {
	let table = TokenBuckets::<String>::default();
	let now = Instant::now();

	requests(&table, ONE_IN_FIVE_SECONDS, now)("a", 0).expect("first request");

	table
		.check_at("a", || panic!("known key built again"), ONE_IN_FIVE_SECONDS, REFUSED, now)
		.expect("second request");
}

#[test]
fn a_limit_that_is_off_stores_nothing() {
	let table = TokenBuckets::<String>::default();
	let now = Instant::now();
	let off = |rate, burst| Limit { rate, burst };

	for off in [Limit::OFF, off(0.0, 3), off(1.0, 0), off(-1.0, 3), off(f64::NAN, 3)] {
		for _ in 0..10 {
			requests(&table, off, now)("a", 0).expect("a limit that is off refuses nothing");
		}
	}

	assert_eq!(keys(&table), [""; 0]);
}
