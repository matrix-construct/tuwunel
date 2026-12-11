//! Builds a room's legacy snapshots into one chain of versions in handle order.
//!
//! A snapshot becomes a one-version side group on the chain's tail when the
//! snapshot after it differs from the tail in strictly fewer cells than from
//! it; a tie extends the chain. Every snapshot keeps its handle as its
//! position.

#[cfg(test)]
mod tests;

use futures::Stream;
use ruma::RoomId;
use tuwunel_core::{
	Result, implement,
	itertools::{EitherOrBoth, Itertools},
	smallvec::SmallVec,
	utils::TryReadyExt,
};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{
	legacy::{Cells, Snapshot},
	sink::Sink,
};
use crate::rooms::{
	manifold::{At, Change, key::encoded_cmp, version_rows},
	short::ShortStateHash,
};

// A version's changes in stored order; most versions change one cell.
type Changes = SmallVec<[Change; 1]>;

// A change as a merge of two states yields it, its cell borrowed.
type ChangeRef<'c> = (&'c TypeStateKey, Option<ShortEventId>);

type Placed = (ShortStateHash, Cells);

/// What building one room wrote.
///
/// An unreadable snapshot is counted and gets no version.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Built {
	/// Chain versions written.
	pub chain: u64,

	/// One-version side groups written.
	pub detours: u64,

	/// Snapshots that did not read.
	pub unreadable: u64,

	/// Entries left out of the snapshots that did.
	pub dropped: u64,
}

// The state a snapshot waiting to be placed is weighed against: the next
// readable snapshot's, or after the last, the pointer's.
#[derive(Clone, Copy)]
enum Lookahead<'a> {
	Next(&'a Cells),
	Pointer,
}

// A room's build in progress.
struct Build<'a> {
	room_id: &'a RoomId,
	pointer: Option<ShortStateHash>,
	tail: Option<Placed>,
	pending: Option<Placed>,

	// The pointer's cells once neither `pending` nor `tail` holds them.
	pointer_state: Option<Cells>,
	built: Built,
}

/// Builds one room's versions from its snapshots, in handle order, into a sink.
///
/// The last snapshot is weighed against the pointer's state, met as its
/// snapshot streamed by. The caller ends the room with [`Sink::room_done`].
///
/// # Errors
///
/// A snapshot read or a sink write fails.
pub async fn build_room<Snapshots, S>(
	room_id: &RoomId,
	snapshots: Snapshots,
	pointer: Option<ShortStateHash>,
	sink: &mut S,
) -> Result<Built>
where
	Snapshots: Stream<Item = Result<Snapshot>> + Send,
	S: Sink + Send,
{
	let build = Build {
		room_id,
		pointer,
		tail: None,
		pending: None,
		pointer_state: None,
		built: Built::default(),
	};

	let (build, sink) = snapshots
		.ready_try_fold((build, sink), |(build, sink), snapshot| {
			build
				.step(snapshot, sink)
				.map(|build| (build, sink))
		})
		.await?;

	build
		.place(Lookahead::Pointer, sink)
		.map(|build| build.built)
}

/// Takes one snapshot in its turn.
///
/// An unreadable one is counted and passed over, leaving the pending snapshot
/// waiting; a readable one places the pending snapshot, then waits on the next.
#[implement(Build, params = "<'_>")]
fn step<S: Sink>(self, snapshot: Snapshot, sink: &mut S) -> Result<Self> {
	let Snapshot { handle, state, dropped } = snapshot;

	debug_assert!(
		self.pending
			.as_ref()
			.or(self.tail.as_ref())
			.is_none_or(|&(last, _)| last < handle),
		"a room's snapshots come in handle order",
	);

	let built = Built {
		dropped: self.built.dropped.saturating_add(dropped),
		..self.built
	};

	let Some(cells) = state else {
		let built = Built {
			unreadable: built.unreadable.saturating_add(1),
			..built
		};

		return Ok(Self { built, ..self });
	};

	let build = Self { built, ..self }.place(Lookahead::Next(&cells), sink)?;

	Ok(Self { pending: Some((handle, cells)), ..build })
}

/// Places the pending snapshot on the chain or in a side group, weighed against
/// its lookahead.
///
/// The cells the build lets go of, a detour's or a replaced tail's, are kept
/// when they are the pointer's.
#[implement(Build, params = "<'_>")]
fn place<S: Sink>(self, lookahead: Lookahead<'_>, sink: &mut S) -> Result<Self> {
	let Some((handle, cells)) = self.pending else {
		return Ok(self);
	};

	let next = match lookahead {
		| Lookahead::Next(next) => Some(next),
		| Lookahead::Pointer =>
			pointer_cells(self.pointer, self.pointer_state.as_ref(), self.tail.as_ref()),
	};

	let (at, changes) = placed(self.tail.as_ref(), handle, &cells, next);

	emit(sink, self.room_id, at, &changes)?;

	let (tail, released) = match at {
		| At::Chain(_) => (Some((handle, cells)), self.tail),
		| At::Side { .. } => (self.tail, Some((handle, cells))),
	};

	let pointer_state = kept(self.pointer, self.pointer_state, released);

	Ok(Self {
		tail,
		pending: None,
		pointer_state,
		built: self.built.counted(at),
		..self
	})
}

#[implement(Built)]
fn counted(self, at: At) -> Self {
	match at {
		| At::Chain(_) => Self {
			chain: self.chain.saturating_add(1),
			..self
		},
		| At::Side { .. } => Self {
			detours: self.detours.saturating_add(1),
			..self
		},
	}
}

/// Says where a snapshot goes and what it changes there.
///
/// The first is the chain's start. A later one becomes a side version on the
/// tail only when its lookahead differs in fewer cells from the tail than from
/// it. Either way its changes are against the tail.
fn placed(
	tail: Option<&Placed>,
	handle: ShortStateHash,
	cells: &Cells,
	next: Option<&Cells>,
) -> (At, Changes) {
	let Some((anchor, base)) = tail else {
		return (At::Chain(handle), owned(changes(&Cells::new(), cells)).collect());
	};

	let at = match next {
		| Some(next) if nearer_the_tail(base, cells, next) => At::Side {
			group: handle,
			position: handle,
			anchor: *anchor,
		},
		| _ => At::Chain(handle),
	};

	(at, owned(changes(base, cells)).collect())
}

// Whether `next` differs from the tail in strictly fewer cells than from the
// snapshot; the two walks stop once either decides.
fn nearer_the_tail(tail: &Cells, cells: &Cells, next: &Cells) -> bool {
	let mut from_tail = changes(tail, next);

	changes(cells, next).any(|_| from_tail.next().is_none())
}

/// Yields the cells `to` changes from `from`: its event where it differs or is
/// new, `None` where `from` holds a cell `to` lacks.
///
/// Both are in stored order, and so are the changes.
fn changes<'c>(from: &'c Cells, to: &'c Cells) -> impl Iterator<Item = ChangeRef<'c>> {
	from.iter()
		.merge_join_by(to, |(was, _), (cell, _)| encoded_cmp(was, cell))
		.filter_map(|pair| match pair {
			| EitherOrBoth::Both((_, was), (cell, event)) =>
				was.ne(event).then_some((cell, Some(*event))),
			| EitherOrBoth::Left((cell, _)) => Some((cell, None)),
			| EitherOrBoth::Right((cell, event)) => Some((cell, Some(*event))),
		})
}

fn owned<'c, Refs>(changes: Refs) -> impl Iterator<Item = Change>
where
	Refs: Iterator<Item = ChangeRef<'c>>,
{
	changes.map(|(cell, event)| (cell.clone(), event))
}

fn emit<S: Sink>(sink: &mut S, room_id: &RoomId, at: At, changes: &[Change]) -> Result {
	version_rows(room_id, at, changes).try_for_each(|put| sink.put(put))
}

// The pointer's state while the build holds it: kept after its release, or
// the tail's.
fn pointer_cells<'b>(
	pointer: Option<ShortStateHash>,
	kept: Option<&'b Cells>,
	tail: Option<&'b Placed>,
) -> Option<&'b Cells> {
	kept.or_else(|| {
		tail.filter(|&&(handle, _)| Some(handle) == pointer)
			.map(|(_, cells)| cells)
	})
}

fn kept(
	pointer: Option<ShortStateHash>,
	kept: Option<Cells>,
	released: Option<Placed>,
) -> Option<Cells> {
	kept.or_else(|| {
		released
			.filter(|&(handle, _)| Some(handle) == pointer)
			.map(|(_, cells)| cells)
	})
}
