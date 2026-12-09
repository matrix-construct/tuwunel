use std::{
	ops::ControlFlow::{self, Break, Continue},
	pin::Pin,
};

use futures::{
	Stream,
	task::{Context, Poll},
};
use tuwunel_core::{Err, Result, implement};

#[cfg(test)]
use super::Moves;
use super::State;
use crate::{KeyBuf, SEP, keyval::KeyVal};

/// Rows a run cursor steps over inside one run before it reseeks instead.
pub const RESEEK_AFTER: usize = 16;

/// Bytes of the position ending a run's key, after its separator.
const POSITION: usize = size_of::<u64>();

/// The stored form of position zero, the oldest a run can hold.
const OLDEST: Position = [u8::MAX; POSITION];

/// A position as keys store it: complemented and big-endian, so a run's rows
/// sort newest first.
type Position = [u8; POSITION];

/// What one inspected row makes of the stream: an item, the end, or neither.
type Inspection<T> = ControlFlow<Option<Result<T>>>;

/// Streams the rows each run under a prefix holds at one or two targets.
///
/// A run is the keys sharing everything before their trailing position. The
/// cursor yields each run's newest row at or below each target, inspecting the
/// landed row before it moves: it steps a bounded number of rows inside a run
/// and then reseeks its own iterator instead.
pub(crate) struct Runs<'a, F> {
	state: State<'a>,
	prefix: KeyBuf,
	/// The targets in stored form, newest first.
	targets: [Position; 2],
	project: F,
	walk: Walk,
	done: bool,
}

/// The open run, and what the cursor seeks in it.
struct Walk {
	/// The open run with its separator; empty before the first run.
	run: KeyBuf,
	phase: Phase,
	/// Rows stepped over since the phase began or the last reseek.
	steps: usize,
}

/// What the cursor seeks in the open run.
#[derive(Clone, Copy)]
enum Phase {
	/// The newest row at or below the target with this index.
	Target(usize),

	/// The next run, every target having been answered.
	Exit,
}

impl<F, T> Stream for Runs<'_, F>
where
	F: for<'k> Fn(KeyVal<'k>) -> Result<T>,
{
	type Item = Result<T>;

	fn poll_next(self: Pin<&mut Self>, _ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.get_mut();

		// Database cursors never pend after the initial seek.
		loop {
			if let Break(item) = this.inspect() {
				return Poll::Ready(item);
			}
		}
	}
}

// No field is structurally pinned, so the projection need not be Unpin.
impl<F> Unpin for Runs<'_, F> {}

#[implement(Runs, generics = "<'a, F>", params = "<'a, F>")]
pub(crate) fn new(state: State<'a>, prefix: KeyBuf, targets: [u64; 2], project: F) -> Self {
	debug_assert!(targets[0] >= targets[1], "run targets must not ascend");

	let walk = Walk {
		run: KeyBuf::new(),
		phase: Phase::Target(0),
		steps: 0,
	};

	Self {
		state,
		prefix,
		targets: targets.map(|target| u64::to_be_bytes(!target)),
		project,
		walk,
		done: false,
	}
}

#[cfg(test)]
#[implement(Runs, generics = "<'a, F>", params = "<'a, F>")]
#[inline]
pub(crate) fn moves(&self) -> Moves { self.state.moves }

/// Inspects the landed row and moves past it.
///
/// The projection consumes the borrowed row before the iterator moves, so the
/// item holds none of its bytes.
#[implement(Runs, generics = "<'a, F>", params = "<'a, F>")]
fn inspect<T>(&mut self) -> Inspection<T>
where
	F: for<'k> Fn(KeyVal<'k>) -> Result<T>,
{
	if self.done {
		return Break(None);
	}

	let Some((key, val)) = self.state.fetch() else {
		let error = self.state.error().map(Err);

		return self.end(error);
	};

	if !key.starts_with(&self.prefix) {
		return self.end(None);
	}

	if !self.walk.holds(key) {
		let opened = run_of(&self.prefix, key).filter(|_| !self.walk.extended_by(key));
		let Some(run) = opened else {
			// A malformed key can sort among a run's rows, so the run stays open past it.
			self.state.step();
			return Break(Some(Err!(Database("A key under the run prefix is not a run's row."))));
		};

		self.walk.open(run);
	}

	let position = &key[self.walk.run.len()..];
	let item = next_phase(self.walk.phase, position, &self.targets).map(|next| {
		self.walk.answered(next);
		(self.project)((key, val))
	});

	self.walk.advance(&mut self.state, &self.targets);
	item.map_or(Continue(()), |item| Break(Some(item)))
}

#[implement(Runs, generics = "<'a, F>", params = "<'a, F>")]
fn end<T>(&mut self, last: Option<Result<T>>) -> Inspection<T> {
	self.done = true;
	Break(last)
}

#[implement(Walk)]
fn holds(&self, key: &[u8]) -> bool {
	!self.run.is_empty()
		&& key.len() == self.run.len().saturating_add(POSITION)
		&& key.starts_with(&self.run)
}

/// Finds the run a key opens: the key before its position, when a separator
/// ends it past the prefix.
fn run_of<'k>(prefix: &[u8], key: &'k [u8]) -> Option<&'k [u8]> {
	split_run(key).filter(|run| run.len() > prefix.len())
}

/// Splits a row's key into its run's key: everything before its eight-byte
/// position, the separator ending the run included.
///
/// Returns `None` for a key shorter than a position, or one whose byte before
/// the position is not a separator.
pub(super) fn split_run(key: &[u8]) -> Option<&[u8]> {
	key.split_last_chunk::<POSITION>()
		.map(|(run, _)| run)
		.filter(|run| run.ends_with(&[SEP]))
}

/// Whether a key extends the open run's key.
///
/// No run's key begins another's, so a key that is not one of the open run's
/// rows yet extends its key does not decode; opening it as a run would restart
/// the open run's targets on its later rows.
#[implement(Walk)]
fn extended_by(&self, key: &[u8]) -> bool { !self.run.is_empty() && key.starts_with(&self.run) }

#[implement(Walk)]
fn open(&mut self, run: &[u8]) {
	self.run.clear();
	self.run.extend_from_slice(run);
	self.phase = Phase::Target(0);
	self.steps = 0;
}

/// Returns the phase after a row that answers the phase's target, or `None`
/// when the row answers none.
///
/// A row answering the newer target may still be newer than the older one, and
/// a later row then answers that.
fn next_phase(phase: Phase, position: &[u8], targets: &[Position; 2]) -> Option<Phase> {
	match phase {
		| Phase::Exit => None,
		| Phase::Target(target) if position < targets[target].as_slice() => None,
		| Phase::Target(0) if position < targets[1].as_slice() => Some(Phase::Target(1)),
		| Phase::Target(_) => Some(Phase::Exit),
	}
}

#[implement(Walk)]
fn answered(&mut self, next: Phase) {
	self.phase = next;
	self.steps = 0;
}

/// Moves to the next row: one step while the phase's budget lasts, else a
/// reseek within the open run.
#[implement(Walk)]
fn advance(&mut self, state: &mut State<'_>, targets: &[Position; 2]) {
	if self.take_step() {
		state.step();
	} else {
		self.reseek(state, targets);
	}
}

/// Spends one step of the phase's budget, or when it is spent, restarts it for
/// the reseek that replaces the step.
#[implement(Walk)]
fn take_step(&mut self) -> bool {
	let step = self.steps < RESEEK_AFTER;

	self.steps = if step { self.steps.saturating_add(1) } else { 0 };
	step
}

/// Reseeks the open run's row at the phase's target, or once every target is
/// answered, its oldest possible position.
///
/// Rows the reseek passes over are never inspected. Landing on a row at that
/// oldest position leaves the cursor in the run, and the next inspection steps
/// past it.
#[implement(Walk)]
fn reseek(&mut self, state: &mut State<'_>, targets: &[Position; 2]) {
	let target = match self.phase {
		| Phase::Target(target) => targets[target],
		| Phase::Exit => OLDEST,
	};

	let run_len = self.run.len();

	self.run.extend_from_slice(&target);
	state.reseek(&self.run);
	self.run.truncate(run_len);
}
