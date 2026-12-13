use std::time::{Duration, Instant};

use futures::future::ready;
use tuwunel_core::err;

use super::{Breaker, Pass, Verdict};

/// The probe's claim, the receiver's timeout.
const PROBE: Duration = Duration::from_secs(10);

#[test]
fn a_fault_skips_the_receiver_until_its_window_ends() {
	let (breaker, start) = faulted("a");

	assert!(!asked(&breaker, "a", at(start, 500)));
	assert_window(&breaker, start, 1000);
}

fn faulted(receiver: &str) -> (Breaker, Instant) {
	let (breaker, start) = (Breaker::default(), Instant::now());
	let pass = admitted(&breaker, receiver, start);

	breaker.record_fault(receiver, pass, start);

	(breaker, start)
}

fn admitted(breaker: &Breaker, receiver: &str, now: Instant) -> Pass {
	breaker
		.admit(receiver, now, PROBE)
		.expect("a receiver without faults is asked")
}

fn asked(breaker: &Breaker, receiver: &str, now: Instant) -> bool {
	breaker.admit(receiver, now, PROBE).is_some()
}

fn at(start: Instant, millis: u64) -> Instant {
	start
		.checked_add(Duration::from_millis(millis))
		.expect("test instant within range")
}

/// Asserts that the window opened at `opened` ends `millis` later.
///
/// Until then `a` is skipped; at that instant it is asked, which claims the
/// probe returned.
fn assert_window(breaker: &Breaker, opened: Instant, millis: u64) -> Pass {
	let expiry = at(opened, millis);

	assert!(!asked(breaker, "a", before(expiry)), "skipped through {millis} ms");

	breaker
		.admit("a", expiry, PROBE)
		.expect("asked at the window's end")
}

fn before(instant: Instant) -> Instant {
	instant
		.checked_sub(Duration::from_millis(1))
		.expect("test instant within range")
}

#[test]
fn one_probe_goes_out_while_others_skip() {
	let (breaker, start) = faulted("a");
	let expiry = at(start, 1000);
	let released = at(expiry, 10_000);

	assert!(asked(&breaker, "a", expiry));
	assert!(!asked(&breaker, "a", expiry));
	assert!(!asked(&breaker, "a", before(released)));
	assert!(asked(&breaker, "a", released));
}

#[test]
fn an_answer_ends_the_streak() {
	let (breaker, start) = faulted("a");
	let expiry = at(start, 1000);

	assert!(asked(&breaker, "a", expiry));

	breaker.record_answer("a");

	assert!(asked(&breaker, "a", expiry));
	assert!(asked(&breaker, "a", expiry));
}

#[test]
fn faults_widen_the_window_to_its_cap() {
	let (breaker, start) = faulted("a");
	let windows = [1_000, 4_000, 9_000, 16_000, 25_000, 36_000, 49_000, 60_000, 60_000];

	windows.into_iter().fold(start, |opened, window| {
		let probe = assert_window(&breaker, opened, window);
		let expiry = at(opened, window);

		breaker.record_fault("a", probe, expiry);
		expiry
	});
}

#[test]
fn receivers_back_off_alone() {
	let (breaker, start) = faulted("a");

	assert!(!asked(&breaker, "a", start));
	assert!(asked(&breaker, "b", start));
}

#[test]
fn a_burst_of_faults_counts_once() {
	let (breaker, start) = (Breaker::default(), Instant::now());
	let burst =
		[0, 1, 2, 3, 4, 5].map(|millis| (admitted(&breaker, "a", start), at(start, millis)));

	for (pass, now) in burst {
		breaker.record_fault("a", pass, now);
	}

	assert_window(&breaker, start, 1000);
}

#[test]
fn only_the_probe_widens_the_window() {
	let (breaker, start) = (Breaker::default(), Instant::now());
	let [first, late] = [(); 2].map(|()| admitted(&breaker, "a", start));

	breaker.record_fault("a", first, start);

	assert_window(&breaker, start, 1000);

	breaker.record_fault("a", late, at(start, 1500));

	assert!(!asked(&breaker, "a", at(start, 5500)), "the probe's claim held");
	assert!(asked(&breaker, "a", at(start, 11_000)), "the window did not widen");
}

#[test]
fn a_probe_of_an_earlier_streak_never_widens_the_window() {
	let (breaker, start) = faulted("a");
	let stale = assert_window(&breaker, start, 1000);

	breaker.record_answer("a");

	let pass = admitted(&breaker, "a", at(start, 2000));

	breaker.record_fault("a", pass, at(start, 2000));

	let current = breaker.admit("a", at(start, 3000), Duration::ZERO);

	assert!(current.is_some(), "the new window ended");

	breaker.record_fault("a", stale, at(start, 3500));

	assert!(!asked(&breaker, "a", at(start, 3999)), "the new probe's claim held");
	assert!(asked(&breaker, "a", at(start, 4000)), "the window did not widen");
}

#[test]
fn a_probe_fault_after_its_claim_lapsed_still_widens_the_window() {
	let (breaker, start) = faulted("a");
	let lapsed = assert_window(&breaker, start, 1000);
	let current = breaker
		.admit("a", at(start, 11_000), PROBE)
		.expect("the lapsed claim freed the probe");

	breaker.record_fault("a", lapsed, at(start, 11_001));
	breaker.record_fault("a", current, at(start, 21_002));

	assert_window(&breaker, at(start, 21_002), 9000);
}

#[test]
fn a_late_recorded_fault_never_moves_the_window_back() {
	let (breaker, start) = faulted("a");
	let lapsed = assert_window(&breaker, start, 1000);
	let current = breaker
		.admit("a", at(start, 11_000), PROBE)
		.expect("the lapsed claim freed the probe");

	breaker.record_fault("a", current, at(start, 21_002));
	breaker.record_fault("a", lapsed, at(start, 11_001));

	assert_window(&breaker, at(start, 21_002), 9000);
}

#[test]
fn a_zero_timeout_still_claims_the_probe() { assert_probe_claim(Duration::ZERO, 1000); }

#[test]
fn a_long_timeout_claims_the_probe_for_a_minute() {
	assert_probe_claim(Duration::from_mins(2), 60_000);
}

/// Asserts that a probe admitted with `timeout` holds its claim for `millis`.
fn assert_probe_claim(timeout: Duration, millis: u64) {
	let (breaker, start) = faulted("a");
	let expiry = at(start, 1000);
	let released = at(expiry, millis);
	let claimed = breaker.admit("a", expiry, timeout);

	assert!(claimed.is_some(), "the window ended");
	assert!(!asked(&breaker, "a", expiry));
	assert!(!asked(&breaker, "a", before(released)));
	assert!(asked(&breaker, "a", released));
}

/// An ask that faults opens the window, inside which the receiver is skipped
/// without being asked.
///
/// The skipped ask never builds its request, since an ask that did would
/// answer `Allow` here; another receiver is asked as before.
#[tokio::test]
async fn a_faulted_ask_skips_the_receiver_unasked() {
	let breaker = Breaker::default();
	let fault = breaker
		.ask("a", PROBE, || ready(Verdict::Fault(err!("scripted fault"))))
		.await;

	let skipped = breaker
		.ask("a", PROBE, || ready(Verdict::Allow))
		.await;

	let other = breaker
		.ask("b", PROBE, || ready(Verdict::Allow))
		.await;

	assert!(matches!(fault, Verdict::Fault(_)), "{fault:?}");
	assert!(matches!(skipped, Verdict::Skipped), "{skipped:?}");
	assert!(matches!(other, Verdict::Allow), "{other:?}");
}

/// An allow and a deny are both answers, and either ends the streak.
///
/// Only a fault keeps the receiver backing off, so a receiver that denies
/// every event is asked about each as any healthy receiver is.
#[test]
fn an_answer_of_either_kind_ends_the_streak() {
	for verdict in [Verdict::Allow, Verdict::Deny(None)] {
		let (breaker, start) = faulted("a");
		let probe = assert_window(&breaker, start, 1000);

		breaker.record("a", probe, &verdict);

		assert!(asked(&breaker, "a", at(start, 1000)), "{verdict:?}");
	}
}
