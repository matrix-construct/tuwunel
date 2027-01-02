//! Builds a room's legacy snapshots into one chain of versions in handle order.
//!
//! A snapshot becomes a one-version side group on the chain's tail when the
//! snapshot after it differs from the tail in strictly fewer cells than from
//! it; a tie extends the chain. Every snapshot keeps its handle as its
//! position. The state at a room's pointer also becomes its current state, unless
//! the pointer is skipped.

#[cfg(test)]
mod tests;

use std::collections::btree_map::Iter;

use futures::{Stream, StreamExt, TryFutureExt, stream::unfold};
use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::{
	Err, Result, error, implement,
	itertools::{EitherOrBoth, Itertools},
	smallvec::SmallVec,
	utils::{IterStream, OptionExt, TryReadyExt, math::try_into},
};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{
	census::{Census, Room},
	legacy::{Cells, Legacy, Snapshot},
	sink::Sink,
};
use crate::rooms::{
	manifold::{At, Change, current_rows, key::encoded_cmp, version_rows},
	short::ShortStateHash,
};

// A version's changes in stored order; most versions change one cell.
type Changes = SmallVec<[Change; 1]>;

// A change as a merge of two states yields it, its cell borrowed.
type ChangeRef<'c> = (&'c TypeStateKey, Option<ShortEventId>);

type Placed = (ShortStateHash, Cells);

// The rooms left to build and the sink their rows go to; none once a room
// fails.
type Rooms<'rooms, 'run, S> = Option<(Iter<'rooms, OwnedRoomId, Room>, &'run mut S)>;

type Item<'rooms> = Result<(&'rooms RoomId, Built)>;

/// What building one room wrote.
///
/// An unreadable snapshot is counted and gets no version. A pointer whose
/// state neither streamed by nor was adopted is skipped: the room gets no head,
/// and its pointer stays as it is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Built {
	/// Where the room's state ends; none when nothing readable reaches it.
	pub head: Option<Head>,

	/// Whether the room's pointer stays as it is because its snapshot did not
	/// read here.
	pub skipped: bool,

	/// Chain versions written.
	pub chain: u64,

	/// One-version side groups written.
	pub detours: u64,

	/// Snapshots that did not read.
	pub unreadable: u64,

	/// Entries left out of the snapshots that did.
	pub dropped: u64,

	/// The most cells one of the room's snapshots held as read.
	pub largest: u64,

	/// Cells of the room's current state; zero when the room has no pointer or its
	/// pointer is skipped.
	pub current: u64,
}

/// Where a room's state ends after the migration.
///
/// The two handles differ when the pointer's state was copied to a new chain
/// version: `version` is the copy's drawn position, and `snapshot` the legacy
/// handle the copy must read as.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Head {
	/// The version the room's readers are pointed at.
	pub version: ShortStateHash,

	/// The legacy snapshot that version must read as.
	pub snapshot: ShortStateHash,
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

	// The pointer's cells: held from adoption, or once `pending` and `tail` let them go.
	pointer_state: Option<Cells>,
	built: Built,
}

/// Builds every room of a census into a sink, a room at a time, reading each
/// snapshot in turn.
///
/// A room that fails is the last item: the sink may still hold its rows
/// unwritten.
pub fn build_rooms<'rooms, 'run, S>(
	legacy: &'run Legacy,
	census: &'rooms Census,
	sink: &'run mut S,
) -> impl Stream<Item = Item<'rooms>> + Send + 'run
where
	'rooms: 'run,
	S: Sink + Send,
{
	let ceiling = census.ceiling;

	unfold(Some((census.rooms.iter(), sink)), move |rooms| {
		next_room(legacy, ceiling, rooms)
	})
}

async fn next_room<'rooms, 'run, S>(
	legacy: &'run Legacy,
	ceiling: ShortStateHash,
	rooms: Rooms<'rooms, 'run, S>,
) -> Option<(Item<'rooms>, Rooms<'rooms, 'run, S>)>
where
	S: Sink + Send,
{
	let (rooms, sink) = rooms?;
	let ((room_id, room), rooms) = split_next(rooms)?;
	let snapshots = room
		.handles
		.iter()
		.copied()
		.stream()
		.then(move |handle| legacy.full_state(handle));

	let built = adopted(legacy, room)
		.and_then(|adopted| build_room(room_id, snapshots, room.pointer, adopted, ceiling, sink))
		.await
		.and_then(|built| sink.room_done().map(|()| built));

	let rooms = built.is_ok().then_some((rooms, sink));
	let item = built.map(|built| (&**room_id, built));

	Some((item, rooms))
}

// The snapshot whose state the room adopts, if any, read whole.
async fn adopted(legacy: &Legacy, room: &Room) -> Result<Option<Snapshot>> {
	room.pointer
		.filter(|_| room.adopted)
		.map_async(|pointer| legacy.full_state(pointer))
		.await
		.transpose()
}

/// Builds one room's versions from its snapshots, in handle order, into a sink.
///
/// The last snapshot is weighed against the pointer's state, met as its
/// snapshot streamed by or adopted. The room ends at the chain's tail when that
/// is the pointer or there is no pointer, and otherwise at a copy of the
/// pointer's state, drawn above `ceiling`, the highest handle any room of the
/// census places at. A pointer whose state neither streamed by nor was adopted
/// is skipped: the room gets no head. A room with a pointer and a head also gets
/// its current state, the pointer's state under the head's version. The caller
/// ends the room with [`Sink::room_done`].
///
/// `adopted` is the pointer's snapshot when no room claims it: its state is
/// held from the start, never placed.
///
/// # Errors
///
/// A snapshot read, a sink write or the copy's draw fails, or the copy's drawn
/// position does not exceed `ceiling`.
pub async fn build_room<Snapshots, S>(
	room_id: &RoomId,
	snapshots: Snapshots,
	pointer: Option<ShortStateHash>,
	adopted: Option<Snapshot>,
	ceiling: ShortStateHash,
	sink: &mut S,
) -> Result<Built>
where
	Snapshots: Stream<Item = Result<Snapshot>> + Send,
	S: Sink + Send,
{
	let build = Build::new(room_id, pointer, adopted)?;

	let (build, sink) = snapshots
		.ready_try_fold((build, sink), |(build, sink), snapshot| {
			build
				.step(snapshot, sink)
				.map(|build| (build, sink))
		})
		.await?;

	build
		.place(Lookahead::Pointer, sink)?
		.ended(ceiling, sink)
}

/// Starts a room's build, holding the state the room adopts, if any.
///
/// An adopted snapshot that does not read leaves the pointer without a state,
/// so the room is skipped; the census counted its handle.
#[implement(Build, generics = "<'a>", params = "<'a>")]
fn new(
	room_id: &'a RoomId,
	pointer: Option<ShortStateHash>,
	adopted: Option<Snapshot>,
) -> Result<Self> {
	let (pointer_state, dropped) = adopted
		.map(|Snapshot { state, dropped, .. }| (state, dropped))
		.unwrap_or_default();

	let largest = pointer_state.as_ref().map_or(0, Vec::len);
	let built = Built {
		dropped,
		largest: try_into(largest)?,
		..Built::default()
	};

	Ok(Self {
		room_id,
		pointer,
		tail: None,
		pending: None,
		pointer_state,
		built,
	})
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

	let built = Built {
		largest: built.largest.max(try_into(cells.len())?),
		..built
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

/// Ends the build where the room's state ends.
///
/// That is the tail when it is the pointer or there is no pointer, else a copy
/// of the pointer's state; a pointer whose state the build never held is
/// skipped. Where a pointer ends, its state fills the room's current state, after
/// the version it names.
#[implement(Build, params = "<'_>")]
fn ended<S: Sink>(self, ceiling: ShortStateHash, sink: &mut S) -> Result<Built> {
	let Self {
		room_id,
		pointer,
		tail,
		pointer_state,
		built,
		..
	} = self;

	let tail = tail.as_ref();
	let head = |version, snapshot| Head { version, snapshot };

	match (pointer, tail, pointer_state) {
		| (None, ..) => Ok(Built {
			head: tail.map(|&(last, _)| head(last, last)),
			..built
		}),
		| (Some(pointer), Some((last, cells)), _) if *last == pointer => Ok(Built {
			head: Some(head(pointer, pointer)),
			current: fill(sink, room_id, pointer, cells)?,
			..built
		}),
		| (Some(_), _, None) => Ok(Built { skipped: true, ..built }),
		| (Some(pointer), _, Some(state)) => {
			let position = sink.position()?;
			let (at, changes) = copy(room_id, tail, &state, position, ceiling)?;

			emit(sink, room_id, at, &changes)?;

			Ok(Built {
				head: Some(head(position, pointer)),
				current: fill(sink, room_id, position, &state)?,
				..built.counted(at)
			})
		},
	}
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

/// Takes a copy's changes against the tail, refusing a drawn position at or
/// below `ceiling`.
///
/// Meta rows are keyed by handle alone, so the copy must rise above every
/// room's handles, not this room's alone; a refused copy writes nothing.
fn copy(
	room_id: &RoomId,
	tail: Option<&Placed>,
	state: &Cells,
	position: ShortStateHash,
	ceiling: ShortStateHash,
) -> Result<(At, Changes)> {
	if position <= ceiling {
		error!(
			%room_id,
			position,
			ceiling,
			"A drawn state position does not rise above every migrated state."
		);

		let message = "a drawn state position does not rise above every migrated state";
		let room_id = room_id.to_owned();

		return Err!(InconsistentRoomState(message, room_id));
	}

	let empty = Cells::new();
	let base = tail.map_or(&empty, |(_, tail)| tail);

	Ok((At::Chain(position), owned(changes(base, state)).collect()))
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

/// Hands the sink a room's whole current state at a version, and counts its
/// cells.
///
/// A state without cells still has its version row, which the count leaves out.
fn fill<S: Sink>(
	sink: &mut S,
	room_id: &RoomId,
	version: ShortStateHash,
	cells: &[(TypeStateKey, ShortEventId)],
) -> Result<u64> {
	let present = cells
		.iter()
		.map(|(cell, event)| (cell, Some(*event)));

	current_rows(room_id, version, present).try_for_each(|row| sink.current(row))?;
	try_into(cells.len())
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

fn split_next<I: Iterator>(mut items: I) -> Option<(I::Item, I)> {
	items.next().map(|item| (item, items))
}
