//! A step draws its write, and the handles its checks read, from its
//! workload's seed.
//!
//! The write's draws come first and the checks' three after them, in a fixed
//! order, so a seed replays the same steps.

use tuwunel_core::implement;
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{HOT, MEMBER, Op, Picks, Step, Workload};
use crate::rooms::manifold::tests::oracle::{STATE_KEYS, TYPES, cell};

const EVENTS_PER_SEED: u64 = 1_000_000;
const EVENTS_PER_STEP: u64 = 8;
/// Draws the step's write, a cell, and the raw draws its checks pick handles
/// with.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) fn drawn(mut self) -> (Self, Op, Picks) {
	let op = Op::Cell(self.hot_cell(), self.event(0));
	let picks = Picks {
		other: self.rng.next(),
		from: self.rng.next(),
		to: self.rng.next(),
	};

	(self, op, picks)
}

/// Draws the hot cell half the time, so its chain run outgrows the run
/// cursor's steps, else any cell.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn hot_cell(&mut self) -> TypeStateKey {
	match self.rng.below(2) {
		| 0 => cell(MEMBER, HOT),
		| _ => self.any_cell(),
	}
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn any_cell(&mut self) -> TypeStateKey {
	let kind = TYPES[self.rng.below(TYPES.len())];
	let state_key = STATE_KEYS[self.rng.below(STATE_KEYS.len())];

	cell(kind, state_key)
}

/// Numbers the step's events from the seed's first, at most eight a step.
///
/// # Panics
///
/// A step's events past the seed's million, which a later seed numbers.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) fn event(&self, index: u64) -> ShortEventId {
	let Step { seed, step } = self.at;
	let offset = step
		.checked_mul(EVENTS_PER_STEP)
		.and_then(|offset| offset.checked_add(index))
		.filter(|&offset| offset < EVENTS_PER_SEED)
		.expect("a workload's events stay within its seed's million");

	seed.checked_mul(EVENTS_PER_SEED)
		.and_then(|first| first.checked_add(offset))
		.expect("a workload's events fit in a short ID")
}
