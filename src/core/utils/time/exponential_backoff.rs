//! Retry-backoff calculations.
//!
//! The helpers determine whether a retry delay remains active and derive
//! retry-streak caps from duration bounds. Delay calculations saturate at the
//! configured maximum where applicable.

use std::time::Duration;

/// Returns false if the exponential backoff has expired based on the inputs
#[inline]
#[must_use]
pub fn continue_exponential_backoff_secs(
	min: u64,
	max: u64,
	elapsed: Duration,
	tries: u32,
) -> bool {
	exponential_backoff_remaining_secs(min, max, elapsed, tries).is_some()
}

/// Returns false if the exponential backoff has expired based on the inputs
#[inline]
#[must_use]
pub fn continue_exponential_backoff(
	min: Duration,
	max: Duration,
	elapsed: Duration,
	tries: u32,
) -> bool {
	exponential_backoff_remaining(min, max, elapsed, tries).is_some()
}

/// Calculates the remaining exponential-backoff hold from whole-second bounds.
///
/// The bounds are converted to durations before applying the quadratic retry
/// curve. `None` means the hold has elapsed.
#[inline]
#[must_use]
pub fn exponential_backoff_remaining_secs(
	min: u64,
	max: u64,
	elapsed: Duration,
	tries: u32,
) -> Option<Duration> {
	let min = Duration::from_secs(min);
	let max = Duration::from_secs(max);

	exponential_backoff_remaining(min, max, elapsed, tries)
}

/// Calculates the remaining exponential-backoff hold.
///
/// The window grows quadratically with the retry count and is capped at
/// `max`. `None` means the hold has elapsed.
#[inline]
#[must_use]
pub fn exponential_backoff_remaining(
	min: Duration,
	max: Duration,
	elapsed: Duration,
	tries: u32,
) -> Option<Duration> {
	let window = min
		.saturating_mul(tries)
		.saturating_mul(tries)
		.min(max);

	window
		.checked_sub(elapsed)
		.filter(|remaining| !remaining.is_zero())
}

/// Calculates the remaining exponential-backoff hold from whole-second bounds,
/// extended by a requested wait capped at `max`.
///
/// The bounds are converted to durations before applying
/// [`exponential_backoff_remaining_held`]. `None` means the hold has elapsed.
#[inline]
#[must_use]
pub fn exponential_backoff_remaining_held_secs(
	min: u64,
	max: u64,
	elapsed: Duration,
	tries: u32,
	wait: Duration,
) -> Option<Duration> {
	let min = Duration::from_secs(min);
	let max = Duration::from_secs(max);

	exponential_backoff_remaining_held(min, max, elapsed, tries, wait)
}

/// Calculates the remaining exponential-backoff hold, extended by a requested
/// wait capped at `max`.
///
/// The wait, counted from the same start as `elapsed`, extends the curve when
/// it is longer. It is capped at `max`, so a requester cannot hold past what
/// the curve itself allows. `None` means the hold has elapsed.
#[inline]
#[must_use]
pub fn exponential_backoff_remaining_held(
	min: Duration,
	max: Duration,
	elapsed: Duration,
	tries: u32,
	wait: Duration,
) -> Option<Duration> {
	let curve = exponential_backoff_remaining(min, max, elapsed, tries);
	let remaining_wait = wait
		.min(max)
		.checked_sub(elapsed)
		.filter(|remaining| !remaining.is_zero());

	curve.max(remaining_wait)
}

/// Derives a retry-streak cap from the whole-second ratio of `max` to `min`.
///
/// Let `r = max.as_secs() / min.as_secs().max(1)` using integer division. The
/// result is `ceil(sqrt(r))`, clamped to the range `1..=u32::MAX`. Subsecond
/// components and the division remainder are discarded.
#[inline]
#[must_use]
pub fn exponential_backoff_streak_cap(min: Duration, max: Duration) -> u32 {
	let min_secs = min.as_secs().max(1);
	let ratio = max.as_secs().checked_div(min_secs).unwrap_or(0);
	let floor = ratio.isqrt();
	let ceil = if floor.saturating_mul(floor) < ratio {
		floor.saturating_add(1)
	} else {
		floor
	};

	u32::try_from(ceil).unwrap_or(u32::MAX).max(1)
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::{
		exponential_backoff_remaining, exponential_backoff_remaining_held,
		exponential_backoff_remaining_secs,
	};

	#[test]
	fn remaining_tracks_the_quadratic_window() {
		let min = Duration::from_secs(3);
		let max = Duration::from_mins(1);
		let elapsed = Duration::from_secs(5);

		assert_eq!(
			exponential_backoff_remaining(min, max, elapsed, 2),
			Some(Duration::from_secs(7)),
		);
	}

	#[test]
	fn remaining_caps_and_expires_at_the_boundary() {
		let min = Duration::from_secs(3);
		let max = Duration::from_mins(1);
		let elapsed = Duration::from_mins(1);

		assert_eq!(
			exponential_backoff_remaining(min, max, Duration::from_secs(15), 100),
			Some(Duration::from_secs(45)),
		);

		assert_eq!(exponential_backoff_remaining(min, max, elapsed, 100), None);
		assert_eq!(
			exponential_backoff_remaining(Duration::ZERO, max, Duration::ZERO, u32::MAX),
			None,
		);
		assert_eq!(
			exponential_backoff_remaining(
				Duration::MAX,
				Duration::MAX,
				Duration::from_secs(1),
				u32::MAX,
			),
			Duration::MAX.checked_sub(Duration::from_secs(1)),
		);
	}

	#[test]
	fn seconds_wrapper_matches_duration_bounds() {
		let elapsed = Duration::from_secs(5);

		assert_eq!(
			exponential_backoff_remaining_secs(3, 60, elapsed, 2),
			exponential_backoff_remaining(
				Duration::from_secs(3),
				Duration::from_mins(1),
				elapsed,
				2,
			),
		);
	}

	/// A wait longer than the curve holds until it runs out.
	///
	/// Without one, or with one shorter than the curve, the curve alone does.
	#[test]
	fn held_wait_extends_the_curve() {
		let secs = Duration::from_secs;

		for (elapsed, wait, remaining) in [
			(0, 0, Some(5)),
			(0, 30, Some(30)),
			(10, 30, Some(20)),
			(10, 0, None),
			(30, 30, None),
			(0, 2, Some(5)),
		] {
			let held = exponential_backoff_remaining_held(
				secs(5),
				secs(60),
				secs(elapsed),
				1,
				secs(wait),
			);

			assert_eq!(held, remaining.map(secs), "{elapsed}s into a {wait}s wait");
		}
	}

	/// A wait past `max` holds only as long as `max`.
	///
	/// At `max` elapsed, the hold has run out.
	#[test]
	fn held_wait_capped() {
		let secs = Duration::from_secs;
		let held = |elapsed| {
			exponential_backoff_remaining_held(secs(5), secs(10), elapsed, 1, secs(3600))
		};

		assert_eq!(held(secs(0)), Some(secs(10)));
		assert_eq!(held(secs(10)), None);
	}
}
