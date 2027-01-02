use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use futures::{
	FutureExt,
	future::{join, join3},
};

use super::Park;

#[tokio::test]
async fn a_held_park_stops_a_read_until_released() {
	let park = Park::default();
	let passed = AtomicBool::new(false);
	let held = park.hold().await;

	let read = async {
		park.park().await;
		passed.store(true, Relaxed);
	};

	let driver = async {
		park.reached().await;

		assert!(!passed.load(Relaxed), "the read waits while the park is held");

		drop(held);
	};

	join(read, driver).await;

	assert!(passed.load(Relaxed), "the read goes on once the park is released");
}

#[tokio::test]
async fn an_unheld_park_lets_a_read_pass() {
	let park = Park::default();
	let read = park.park().now_or_never();

	assert!(read.is_some(), "the read passes at once");
}

#[tokio::test]
async fn an_unheld_read_leaves_no_arrival() {
	let park = Park::default();

	park.park().await;

	let held = park.hold().await;

	assert!(park.reached().now_or_never().is_none(), "no read has stopped yet");

	let driver = async {
		park.reached().await;
		drop(held);
	};

	join(park.park(), driver).await;
}

#[tokio::test]
async fn a_read_an_earlier_hold_stopped_is_no_arrival() {
	let park = Park::default();
	let held = park.hold().await;

	join(park.park(), async { drop(held) }).await;

	let _held = park.hold().await;

	assert!(park.reached().now_or_never().is_none(), "the earlier read has gone on");
}

#[tokio::test]
async fn a_read_behind_the_next_hold_is_stopped_by_it() {
	let park = Park::default();
	let passed = AtomicBool::new(false);
	let first = park.hold().await;

	// The second hold queues before the read does.
	let second = async {
		let _held = park.hold().await;

		assert!(park.reached().now_or_never().is_some(), "the read is stopped there");
		assert!(!passed.load(Relaxed), "the read waits for the second hold");
	};

	let read = async {
		park.park().await;
		passed.store(true, Relaxed);
	};

	join3(second, read, async { drop(first) }).await;

	assert!(passed.load(Relaxed), "the read goes on after both");
}
