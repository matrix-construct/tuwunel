use std::{cmp::Reverse, time::Duration};

use tokio::time::Instant;

use super::{WakeQueue, appservice_delay, arm_appservice_wake};
use crate::sending::Destination;

#[test]
fn appservice_curve_clamps_before_exponentiation() {
	for (tries, seconds) in [
		(0, 1),
		(1, 2),
		(2, 4),
		(8, 256),
		(9, 512),
		(10, 512),
		(32, 512),
		(u32::MAX, 512),
	] {
		assert_eq!(appservice_delay(tries), Duration::from_secs(seconds));
	}
}

#[test]
fn appservice_failure_wakes_use_jitter_and_dedupe_existing_entries() {
	for (tries, seconds) in [(1, 2), (2, 4), (9, 512), (u32::MAX, 512)] {
		let dest = Destination::Appservice(format!("bridge{tries}"));
		let mut wakes = WakeQueue::new(); // wake arming state out-param
		let started = Instant::now();

		arm_appservice_wake(&mut wakes, dest.clone(), tries);

		let finished = Instant::now();
		let Reverse((due, armed)) = wakes.peek().expect("failure wake");
		let due = *due;
		let maximum = seconds + seconds.max(3) - 1;

		assert_eq!(armed, &dest);
		assert!(due >= started + Duration::from_secs(seconds));
		assert!(due <= finished + Duration::from_secs(maximum));

		arm_appservice_wake(&mut wakes, dest, tries.saturating_add(1));

		assert_eq!(wakes.len(), 1);
		assert_eq!(wakes.peek().expect("same failure wake").0.0, due);
	}
}

/// A stale wake holds an appservice's failure retry back only when it is due
/// within the retry's window.
///
/// The first retry waits 2s and draws under 3s of jitter, so its window closes
/// 4s out. A wake due after that, such as a startup wake at a high pacing
/// index, would otherwise delay the retry until it fires.
#[test]
fn appservice_failure_wake_yields_only_to_a_wake_within_its_window() {
	for (stale_in, held) in [(1, true), (4, true), (60, false)] {
		let dest = Destination::Appservice("bridge".into());
		let started = Instant::now();
		let stale = started + Duration::from_secs(stale_in);
		let mut wakes = WakeQueue::from([Reverse((stale, dest.clone()))]); // arming out-param

		arm_appservice_wake(&mut wakes, dest.clone(), 1);

		let finished = Instant::now();
		let Reverse((due, armed)) = wakes.peek().expect("a wake");

		assert_eq!(armed, &dest);
		if held {
			assert_eq!(wakes.len(), 1, "a wake due by {stale_in}s holds the retry");
			assert_eq!(*due, stale);
		} else {
			assert_eq!(wakes.len(), 2, "a wake due at {stale_in}s does not");
			assert!(*due >= started + Duration::from_secs(2));
			assert!(*due <= finished + Duration::from_secs(4));
		}
	}
}
