//! Backs off a receiver whose event checks fault.
//!
//! After a fault the receiver is not asked about events until its window
//! ends; then one ask goes out as a probe while the others still skip it. An
//! answer ends the streak, and a probe that faults widens the window, up to a
//! minute.

#[cfg(test)]
mod tests;

use std::{
	collections::BTreeMap,
	sync::{
		Mutex,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use tuwunel_core::{config::antispam::Id, implement, utils::continue_exponential_backoff};

use super::request::Verdict;

const BACKOFF_MIN: Duration = Duration::from_secs(1);

/// The widest window, and the longest a probe's claim lasts.
///
/// The next event check probes the receiver once both the window and the
/// claim end, so it bounds how long a failing-open receiver's events go
/// unchecked once it recovers.
const BACKOFF_MAX: Duration = Duration::from_mins(1);

/// The receivers backing off from event checks, by ID.
///
/// Held in memory, not in a column: it is read on every event check, and the
/// map is empty unless a receiver is faulting. A receiver has an entry from
/// its first fault until it answers, or until a restart once it is no longer
/// configured, so the entries are bounded by the receiver IDs configured since
/// startup, never by traffic. Keyed by ID, a streak outlives a configuration
/// reload; a restart asks every receiver afresh.
#[derive(Default)]
pub(super) struct Breaker {
	streaks: Mutex<Streaks>,
	probes: AtomicU64,
}

/// An ask the breaker let through, handed back when it faults.
///
/// A probe carries its claim's ID, so only a probe of the current streak
/// widens the window, never an ask admitted before the streak or a probe of
/// an earlier one.
#[derive(Clone, Copy)]
pub(super) struct Pass(Option<u64>);

type Streaks = BTreeMap<Id, Streak>;

struct Streak {
	/// Faults counted, at most one per window.
	faults: u32,

	/// When the current window opened.
	opened: Instant,

	/// The outstanding probe's claim.
	probe: Option<Probe>,

	/// The first claim ID issued after the streak opened.
	base: u64,
}

#[derive(Clone, Copy)]
struct Probe {
	id: u64,
	claimed: Instant,
	hold: Duration,
}

/// Asks a receiver about an event unless it is backing off, and records the
/// verdict.
///
/// A receiver backing off is not asked, so its verdict is
/// [`Verdict::Skipped`] and nothing is recorded. `timeout` is the receiver's,
/// for the probe's claim.
#[implement(Breaker)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn ask<Ask, Asked>(&self, receiver: &str, timeout: Duration, ask: Ask) -> Verdict
where
	Ask: FnOnce() -> Asked,
	Asked: Future<Output = Verdict>,
{
	let Some(pass) = self.admit(receiver, Instant::now(), timeout) else {
		return Verdict::Skipped;
	};

	let verdict = ask().await;

	self.record(receiver, pass, &verdict);

	verdict
}

/// Whether to ask the receiver about an event now.
///
/// Inside its window a receiver is skipped. The first ask after the window
/// claims the probe for `probe`, the receiver's timeout, held between one
/// second and a minute, so concurrent asks keep skipping it and a probe that
/// never settles frees the claim then.
#[implement(Breaker)]
#[must_use]
pub(super) fn admit(&self, receiver: &str, now: Instant, probe: Duration) -> Option<Pass> {
	let mut streaks = self.streaks.lock().expect("locked");

	match streaks.get_mut(receiver) {
		| None => Some(Pass(None)),
		| Some(streak) if streak.waits(now) => None,
		| Some(streak) => {
			let id = self.probes.fetch_add(1, Ordering::Relaxed);
			let hold = probe.clamp(BACKOFF_MIN, BACKOFF_MAX);

			streak
				.claim(Probe { id, claimed: now, hold })
				.into()
		},
	}
}

#[implement(Breaker)]
fn record(&self, receiver: &str, pass: Pass, verdict: &Verdict) {
	match verdict {
		| Verdict::Allow | Verdict::Deny(_) => self.record_answer(receiver),
		| Verdict::Fault(_) | Verdict::Skipped =>
			self.record_fault(receiver, pass, Instant::now()),
	}
}

/// Records the receiver's answer.
///
/// Either verdict, allow or deny, ends its streak.
#[implement(Breaker)]
pub(super) fn record_answer(&self, receiver: &str) {
	self.streaks
		.lock()
		.expect("locked")
		.remove(receiver);
}

/// Records that an admitted ask faulted.
///
/// A fault opens a window when none is open. Only a probe of the current
/// streak widens an open window, even if its claim has lapsed; other asks'
/// faults leave it as it is, so a burst of asks in flight when the receiver
/// stopped answering counts once.
#[implement(Breaker)]
pub(super) fn record_fault(&self, receiver: &str, pass: Pass, now: Instant) {
	let mut streaks = self.streaks.lock().expect("locked");

	match streaks.get_mut(receiver) {
		| Some(streak) => streak.fault(pass, now),
		| None => {
			let base = self.probes.load(Ordering::Relaxed);
			let streak = Streak {
				faults: 1,
				opened: now,
				probe: None,
				base,
			};

			streaks.insert(receiver.into(), streak);
		},
	}
}

#[implement(Streak)]
fn waits(&self, now: Instant) -> bool {
	let elapsed = now.saturating_duration_since(self.opened);

	continue_exponential_backoff(BACKOFF_MIN, BACKOFF_MAX, elapsed, self.faults)
		|| self.probe.is_some_and(|probe| probe.holds(now))
}

#[implement(Probe)]
fn holds(&self, now: Instant) -> bool { now.saturating_duration_since(self.claimed) < self.hold }

#[implement(Streak)]
fn claim(&mut self, probe: Probe) -> Pass {
	self.probe = Some(probe);

	Pass(Some(probe.id))
}

#[implement(Streak)]
fn fault(&mut self, Pass(claim): Pass, now: Instant) {
	let Some(id) = claim.filter(|&id| id >= self.base) else {
		return;
	};

	self.probe = self.probe.filter(|probe| probe.id != id);
	self.faults = self.faults.saturating_add(1);
	self.opened = self.opened.max(now);
}
