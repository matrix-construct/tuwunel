use std::time::Duration;

use tuwunel_core::{Error, err};
use tuwunel_matrix::{PduCount, PduId, RawPduId};

use super::Failures;

/// A transaction whose 503 came before two 429s reports the longer 429's
/// `Retry-After`, so its retry waits that out.
///
/// An error without a hint never replaces one that has one.
#[test]
fn retain_keeps_the_longest_retry_hint() {
	let errors = [unavailable(), throttled(30), unavailable(), throttled(10)];
	let failures = retained(errors);
	let hint = failures
		.error
		.and_then(|error| error.retry_after());

	assert_eq!(failures.ids.len(), 4);
	assert_eq!(hint, Some(Duration::from_secs(30)));
}

/// Without a hint the first error is the one reported.
///
/// A later error replaces it only by asking to wait longer, which a rate limit
/// that names no wait does not.
#[test]
fn retain_keeps_the_first_error_without_hints() {
	let first = |second| {
		retained([unavailable(), second])
			.error
			.map(|error| error.message())
	};

	assert_eq!(first(err!(BadServerResponse("second"))).as_deref(), Some("first"));
	assert_eq!(first(throttled(0)).as_deref(), Some("first"));
}

fn retained<const N: usize>(errors: [Error; N]) -> Failures {
	let counts = 1_u64..;

	counts
		.zip(errors)
		.fold(Failures::default(), |failures, (count, error)| {
			failures.retain(pdu_id(count), error)
		})
}

fn unavailable() -> Error { err!(BadServerResponse("first")) }

fn throttled(seconds: u64) -> Error {
	Error::limit_exceeded(Duration::from_secs(seconds), "slow down")
}

fn pdu_id(count: u64) -> RawPduId {
	PduId {
		shortroomid: 1,
		count: PduCount::Normal(count),
	}
	.into()
}
