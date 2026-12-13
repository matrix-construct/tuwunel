use std::{
	fmt::{Debug, Formatter, Result as FmtResult},
	ops::Index,
	sync::atomic::{AtomicU64, Ordering},
};

use tuwunel_core::{config::antispam::Callback, implement};

const CALLBACKS: usize = Callback::ALL.len();

/// Snapshot of process-lifetime receiver verdicts, per callback.
///
/// Each receiver asked adds one verdict to its callback's totals, so one
/// action counts once per receiver it asks. Each counter is loaded
/// independently, so totals within one snapshot need not reconcile while asks
/// are in flight. Its `Debug` lists every callback by name.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct Metrics(pub(super) [Verdicts; CALLBACKS]);

/// Verdict counts for one callback.
///
/// Each receiver asked increments exactly one field, so [`Verdicts::asks`] is
/// the callback's ask count.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Verdicts {
	/// Asks the receiver allowed.
	pub allowed: u64,

	/// Asks the receiver denied.
	pub denied: u64,

	/// Asks the receiver did not answer, admitted because the callback fails
	/// open.
	pub fault_open: u64,

	/// Asks the receiver did not answer, refused because the callback fails
	/// closed.
	pub fault_closed: u64,
}

/// How one receiver's ask settled.
///
/// The receiver's `fail_open` for the callback decides a fault, so a fault is
/// either admitted or refused, never both.
#[derive(Clone, Copy)]
pub(super) enum Outcome {
	Allowed,
	Denied,
	FaultOpen,
	FaultClosed,
}

#[derive(Default)]
pub(super) struct Counters([Tally; CALLBACKS]);

#[derive(Default)]
struct Tally {
	allowed: AtomicU64,
	denied: AtomicU64,
	fault_open: AtomicU64,
	fault_closed: AtomicU64,
}

impl Index<Callback> for Metrics {
	type Output = Verdicts;

	#[inline]
	fn index(&self, callback: Callback) -> &Verdicts { &self.0[usize::from(callback)] }
}

impl Debug for Metrics {
	fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
		let callbacks = Callback::ALL
			.into_iter()
			.map(|callback| (callback.as_str(), &self[callback]));

		f.debug_map().entries(callbacks).finish()
	}
}

impl Verdicts {
	/// Asks of the callback, whatever their verdict.
	///
	/// Saturates at `u64::MAX` rather than wrapping.
	#[inline]
	#[must_use]
	pub fn asks(&self) -> u64 {
		self.allowed
			.saturating_add(self.denied)
			.saturating_add(self.fault_open)
			.saturating_add(self.fault_closed)
	}
}

/// Read a snapshot of the receivers' verdict totals.
///
/// Reading does not reset the totals.
#[implement(super::Service)]
#[inline]
#[must_use]
pub fn metrics(&self) -> Metrics { self.counters.snapshot() }

#[implement(Counters)]
#[inline]
pub(super) fn snapshot(&self) -> Metrics { Metrics(self.0.each_ref().map(Tally::snapshot)) }

impl Tally {
	fn snapshot(&self) -> Verdicts {
		Verdicts {
			allowed: self.allowed.load(Ordering::Relaxed),
			denied: self.denied.load(Ordering::Relaxed),
			fault_open: self.fault_open.load(Ordering::Relaxed),
			fault_closed: self.fault_closed.load(Ordering::Relaxed),
		}
	}
}

#[implement(Counters)]
pub(super) fn count(&self, callback: Callback, outcome: Outcome) {
	let tally = &self.0[usize::from(callback)];
	let counter = match outcome {
		| Outcome::Allowed => &tally.allowed,
		| Outcome::Denied => &tally.denied,
		| Outcome::FaultOpen => &tally.fault_open,
		| Outcome::FaultClosed => &tally.fault_closed,
	};

	counter.fetch_add(1, Ordering::Relaxed);
}
