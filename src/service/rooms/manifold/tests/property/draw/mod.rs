//! A step draws its write, and the handles its checks read, from its
//! workload's seed.
//!
//! The write's draws come first and the checks' three after them, in a fixed
//! order, so a seed replays the same steps.

use tuwunel_core::implement;
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{HOT, MEMBER, Op, Picks, Step, Workload, nth};
use crate::rooms::manifold::tests::oracle::{Edit, STATE_KEYS, TYPES, cell};

const OPS: usize = 10;
const MAX_EDITS: usize = 3;
const EVENTS_PER_SEED: u64 = 1_000_000;
const EVENTS_PER_STEP: u64 = 8;
const JOINER: u64 = 3;
/// Draws the step's write and the raw draws its checks pick handles with.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) fn drawn(mut self) -> (Self, Op, Picks) {
	let op = self.op();
	let picks = Picks {
		other: self.rng.next(),
		from: self.rng.next(),
		to: self.rng.next(),
	};

	(self, op, picks)
}

/// Draws a weighted write, chain cells most often.
///
/// Of ten draws, six set a cell, two write a full state, and one each repeat
/// or join.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn op(&mut self) -> Op {
	match self.rng.below(OPS) {
		| 0..=5 => Op::Cell(self.hot_cell(), self.event(0)),
		| 6 | 7 => Op::Full(self.edits(self.tail())),
		| 8 => Op::Repeat(self.present()),
		| _ => Op::Join(self.edits_or_none(self.tail()), self.event(JOINER)),
	}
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

/// Draws edits to a version, none one time in four, so the version's own state
/// is written.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn edits_or_none(&mut self, base: u64) -> Vec<Edit> {
	match self.rng.below(4) {
		| 0 => Vec::new(),
		| _ => self.edits(base),
	}
}

/// Draws one to three edits to a version: each sets any cell to a new event,
/// or one time in four removes a cell the version holds.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn edits(&mut self, base: u64) -> Vec<Edit> {
	let count = self.rng.below(MAX_EDITS).saturating_add(1);

	(0..)
		.take(count)
		.map(|index| match self.rng.below(4) {
			| 0 => (self.held_cell(base), None),
			| _ => (self.any_cell(), Some(self.event(index))),
		})
		.collect()
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn held_cell(&mut self, base: u64) -> TypeStateKey {
	let held = self.oracle.full(base);

	match held.len() {
		| 0 => self.any_cell(),
		| count => {
			let drawn = self.rng.below(count);

			nth(held.into_iter().map(|(cell, _)| cell), drawn)
		},
	}
}

/// Draws a present cell of the tail with its event half the time, else none,
/// for the tail's own state.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn present(&mut self) -> Option<(TypeStateKey, ShortEventId)> {
	let state = self.oracle.full(self.tail());
	let drawn = self
		.rng
		.below(state.len().saturating_mul(2).max(1));

	state.into_iter().nth(drawn)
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
