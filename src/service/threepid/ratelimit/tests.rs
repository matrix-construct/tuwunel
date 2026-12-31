//! Tests for the size of the verification-request allowance.
//!
//! The shared token bucket has its own tests. This one ties the limit used here
//! to the wait a client is told.

use std::time::{Duration, Instant};

use tuwunel_core::utils::token_bucket::TokenBucket;

use super::LIMIT;

#[test]
fn five_requests_pass_and_the_sixth_waits_five_seconds() {
	let now = Instant::now();
	let mut bucket = TokenBucket::opened(LIMIT, now);

	for _ in 1..5 {
		bucket
			.debit(LIMIT, now)
			.expect("within the burst of five");
	}

	assert_eq!(bucket.debit(LIMIT, now), Err(Duration::from_secs(5)));
}
