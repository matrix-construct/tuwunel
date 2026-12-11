//! A seeded workload writes one room's state through every writer, mirroring
//! each write into an oracle.
//!
//! After each step every version reads as the oracle says, the room's pointer
//! has only risen, and every after-state an event's row records names a
//! version holding the event.

mod chain;
mod checks;
mod draw;
mod side;

use std::{collections::BTreeSet, fmt, sync::Arc};

use futures::StreamExt;
use ruma::{OwnedEventId, RoomId, events::StateEventType, room_id};
use tuwunel_core::{
	Error, Result, config::Figment, implement, itertools::Itertools, utils::IterStream,
};
use tuwunel_database::RESEEK_AFTER;
use tuwunel_matrix::{ShortEventId, TypeStateKey, room::state::resolution::StateMap};

use super::{
	oracle::{Edit, Oracle, Seeded, TYPES, cell},
	writer::point,
};
use crate::{
	Services,
	rooms::manifold::{Derived, Prev, meta::Kind},
	test_utils::fixture,
};

const META: &str = "shortstatehash_statemeta";

const CREATE: &str = "m.room.create";
const MEMBER: &str = TYPES[0];
const HOT: &str = "a";

const NO_CHAIN_VERSION: &str = "a state handle names no chain version of its room";

const ROUNDS: usize = 150;

/// Every shape of write the two workloads must take between them.
///
/// Each is a write some writer fault would mishandle, so a run lacking one
/// would show nothing about that fault.
const SHAPES: [Shape; 15] = [
	Shape::ManyCells,
	Shape::ManySideCells,
	Shape::RepeatedCell,
	Shape::RepeatedState,
	Shape::TwoVersionJoin,
	Shape::KeptJoin,
	Shape::Copy,
	Shape::SiblingCopy,
	Shape::CopiedRemoval,
	Shape::LongGroup,
	Shape::LongRun,
	Shape::GroupAlias,
	Shape::MemoAlias,
	Shape::Memo,
	Shape::Recorded,
];

/// A seeded run of writes over one room, mirrored into an oracle.
///
/// Each write is mirrored at the handle the workload predicts before it is
/// staged, so the prepared rows and every later read are checked against what
/// the write meant, not against what the writer produced.
pub(crate) struct Workload<'a> {
	services: &'a Arc<Services>,
	oracle: Oracle,
	rng: Seeded,
	at: Step,
	records: Vec<Record>,
	shapes: BTreeSet<Shape>,
}

/// A workload's seed and the step it is at, which replay a failure.
#[derive(Clone, Copy, Debug)]
struct Step {
	seed: u64,
	step: u64,
}

/// An after-state an event's row records: the step that wrote it, the event,
/// its cell, and its before and after handles.
#[derive(Clone, Debug)]
struct Record {
	writer: &'static str,
	event: ShortEventId,
	cell: TypeStateKey,
	before: u64,
	after: u64,
}

/// One write a step draws, with the events and versions it names.
#[derive(Debug)]
enum Op {
	/// An event's cell on the chain, its row recording both states.
	Cell(TypeStateKey, ShortEventId),

	/// The tail's state with edits, prepared as a full state.
	Full(Vec<Edit>),

	/// A present cell's own event, or the tail's own state when `None`.
	Repeat(Option<(TypeStateKey, ShortEventId)>),

	/// A full state, then a member's join in the same write.
	Join(Vec<Edit>, ShortEventId),

	/// A chain version's state with edits, grouped on it.
	Group(u64, Vec<Edit>),

	/// The tail's state with edits, written ahead with a memo naming it.
	Memo(Vec<Edit>, OwnedEventId),

	/// A cell's event set over any version.
	Branch(u64, TypeStateKey, ShortEventId),

	/// A new prev's cell set over its before-state, with the incoming event's
	/// cell.
	Prev(Prev, TypeStateKey),

	/// A prev whose row records its after-state already.
	Recorded(Record),
}

/// The raw draws a step's checks reduce to handles once the step has written.
struct Picks {
	other: u64,
	from: u64,
	to: u64,
}

/// A shape of write the property test requires its workloads to take.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Shape {
	/// A chain version changing two or more cells.
	ManyCells,

	/// A side version changing two or more cells.
	ManySideCells,

	/// A cell's own event repeated, which kept the tail.
	RepeatedCell,

	/// The tail's own state repeated, which kept the tail.
	RepeatedState,

	/// A join staging two chain versions.
	TwoVersionJoin,

	/// A join whose full state kept the tail.
	KeptJoin,

	/// A group restating another group's rows.
	Copy,

	/// A copy over a continued group's first version, which a group with no
	/// tail row would continue instead.
	SiblingCopy,

	/// A copy restating a removal.
	CopiedRemoval,

	/// A continuation of a continuation.
	LongGroup,

	/// The hot cell set in more chain versions than the run cursor steps over.
	LongRun,

	/// A group of its anchor's own state, which minted nothing.
	GroupAlias,

	/// A memo of the tail's own state, which names the tail.
	MemoAlias,

	/// A memo naming a group written ahead.
	Memo,

	/// A prev answered by its recorded after-state.
	Recorded,
}

/// Two workloads alternate writes on one database, and after each of its
/// writes a workload checks every version of its room against its oracle.
///
/// The second room's id extends the first's, so a write that strays out of its
/// room's keys fails the other workload's checks on its next turn.
#[tokio::test]
async fn the_store_matches_its_oracle_across_seeded_writes() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let first = Workload::new(services, room_id!("!l:x"), 31).await;
	let second = Workload::new(services, room_id!("!l:x.y"), 32).await;
	let (first, second) = (0..ROUNDS)
		.stream()
		.fold((first, second), async |(first, second), _| {
			let first = first.run(1).await;
			let second = second.run(1).await;

			(first, second)
		})
		.await;

	first.check().await;
	second.check().await;

	let shapes: BTreeSet<_> = first.shapes().chain(second.shapes()).collect();

	assert!(
		shapes.is_superset(&SHAPES.into()),
		"{} and {}: the workloads write every shape: {shapes:?}",
		first.at,
		second.at,
	);

	Ok(())
}

/// A pointer naming a handle with no meta row refuses every prepare, and the
/// room's versions still read as written.
///
/// A migration that skipped the pointer's version leaves one; read as a room
/// without state, it would mint a first version and clear the room.
#[tokio::test]
async fn a_pointer_naming_no_version_refuses_every_prepare() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!k:x");
	let workload = Workload::new(services, room_id, 33)
		.await
		.run(40)
		.await;

	let oracle = &workload.oracle;
	let state = state_at(oracle, workload.tail());
	let skipped = services
		.globals
		.pending_count()
		.end
		.saturating_add(100);

	point(services, room_id, skipped).await;

	let (at, pending) = (workload.at, services.globals.pending_count().end);
	let state_lock = services.state.mutex.lock(room_id).await;
	let member = StateEventType::from(MEMBER);
	let one = manifold
		.prepare_cell(room_id, &member, HOT, 1)
		.await;

	assert!(refused(&one), "{at}: a cell over {skipped} is refused: {one:?}");

	let full = manifold
		.prepare_full(room_id, cells(&state))
		.await;

	assert!(refused(&full), "{at}: a full state over {skipped} is refused: {full:?}");

	let group = manifold
		.prepare_group(room_id, skipped, cells(&state))
		.await;

	assert!(refused(&group), "{at}: a group anchored on {skipped} is refused: {group:?}");

	let derived = manifold
		.before_state(room_id, &Derived::State(&state), None, None, &state_lock)
		.await;

	drop(state_lock);

	assert!(
		refused(&derived),
		"{at}: a derived state over {skipped} is refused: {derived:?}"
	);
	assert_eq!(services.globals.pending_count().end, pending, "{at}: no refusal draws a count");

	workload.check().await;

	Ok(())
}

/// Starts a workload on a room without state, its first chain version the
/// room's create event.
///
/// Its events are numbered from `seed` times a million, so workloads with
/// distinct seeds share no event row.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(crate) async fn new(services: &'a Arc<Services>, room_id: &RoomId, seed: u64) -> Self {
	let workload = Self {
		services,
		oracle: Oracle::new(room_id),
		rng: Seeded::new(seed),
		at: Step { seed, step: 0 },
		records: Vec::new(),
		shapes: BTreeSet::new(),
	};

	let create = workload.event(0);
	let workload = workload.cell(cell(CREATE, ""), create).await;

	workload.first_checked().await;
	workload.stepped()
}

/// Runs `steps` writes, checking the store after each.
///
/// Repeated calls continue one seeded sequence, so two runs of one step write
/// what one run of two would.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(crate) async fn run(self, steps: usize) -> Self {
	(0..steps)
		.stream()
		.fold(self, async |workload, _| workload.step().await)
		.await
}

/// The oracle mirroring every write so far.
///
/// It retains the expected state of every version the workload created.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
#[inline]
pub(crate) fn oracle(&self) -> &Oracle { &self.oracle }

/// Checks every version's every read, the deltas of every fifth pair of
/// versions, and the tail rows against the oracle.
///
/// A step checks what it could have changed; this pass reads everything once,
/// the tail rows included, which no step reads.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(crate) async fn check(&self) {
	let oracle = &self.oracle;

	for handle in oracle.handles() {
		self.stored(handle).await;
		self.cells_match(handle).await;
	}

	let pairs = oracle
		.handles()
		.cartesian_product(oracle.handles().collect_vec())
		.step_by(5);

	for (from, to) in pairs {
		self.deltas_match(from, to).await;
	}

	for handle in oracle.handles() {
		self.tail_matches(handle).await;
	}
}

/// Lists the shapes the workload's writes took.
///
/// A version's rows and placement show its own shapes; the steps that leave no
/// version of their own, or whose shape a version cannot show, record theirs as
/// they run.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn shapes(&self) -> impl Iterator<Item = Shape> + '_ {
	let oracle = &self.oracle;
	let sets_hot = |&handle: &u64| {
		let rows = oracle.rows(handle);

		oracle.kind(handle) == Kind::Chain && rows.iter().any(|(cell, _)| is_hot(cell))
	};

	let long_run = oracle
		.handles()
		.filter(sets_hot)
		.count()
		.gt(&RESEEK_AFTER);

	oracle
		.handles()
		.flat_map(|handle| minted_shapes(oracle, handle))
		.chain(long_run.then_some(Shape::LongRun))
		.chain(self.shapes.iter().copied())
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn step(self) -> Self {
	let (tail, last) = (self.tail(), self.last());
	let (workload, op, picks) = self.drawn();
	let workload = workload.wrote(op).await;

	workload.checked(tail, last, picks).await;
	workload.stepped()
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn wrote(self, op: Op) -> Self {
	match op {
		| Op::Cell(cell, event) => self.cell(cell, event).await,
		| Op::Full(edits) => self.full(edits).await,
		| Op::Repeat(present) => self.repeat(present).await,
		| Op::Join(edits, event) => self.join(edits, event).await,
		| Op::Group(anchor, edits) => self.group(anchor, edits).await,
		| Op::Memo(edits, memo) => self.memo(edits, memo).await,
		| Op::Branch(base, cell, event) => self.branch(base, cell, event).await,
		| Op::Prev(prev, incoming) => self.prev(prev, incoming).await,
		| Op::Recorded(record) => self.recorded(record).await,
	}
}

/// Predicts the next position a stage draws.
///
/// The oracle mints a version at it before the write that draws it is staged;
/// nothing else draws a count meanwhile.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn next(&self) -> u64 {
	self.services
		.globals
		.pending_count()
		.end
		.saturating_add(1)
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn tail(&self) -> u64 {
	self.oracle
		.chain_at(u64::MAX)
		.expect("a workload's room has state")
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn last(&self) -> u64 {
	self.oracle
		.handles()
		.last()
		.expect("a workload's room has a version")
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn stepped(self) -> Self {
	let at = Step {
		step: self.at.step.saturating_add(1),
		..self.at
	};

	Self { at, ..self }
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn recorded_by(mut self, record: Option<Record>) -> Self {
	self.records.extend(record);
	self
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
fn seen(mut self, shape: Shape) -> Self {
	self.shapes.insert(shape);
	self
}

impl fmt::Display for Step {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "seed {}, step {}", self.seed, self.step)
	}
}

fn minted_shapes(oracle: &Oracle, handle: u64) -> impl Iterator<Item = Shape> {
	let rows = oracle.rows(handle);
	let parent = oracle.parent(handle);
	let over_side = parent.is_some_and(|parent| oracle.kind(parent) != Kind::Chain);
	let (chain, copy, long) = match oracle.kind(handle) {
		| Kind::Chain => (true, false, false),
		| Kind::Side { group, .. } if group == handle => (false, over_side, false),
		| Kind::Side { group, .. } => (false, false, parent != Some(group)),
	};

	let many = rows.len() >= 2;
	let many_cells = chain && many;
	let many_side_cells = !chain && many;
	let copied_removal = copy && rows.iter().any(|(_, event)| event.is_none());
	let sibling_copy =
		copy && parent.is_some_and(|parent| continued_before(oracle, parent, handle));

	[
		many_cells.then_some(Shape::ManyCells),
		many_side_cells.then_some(Shape::ManySideCells),
		copy.then_some(Shape::Copy),
		sibling_copy.then_some(Shape::SiblingCopy),
		copied_removal.then_some(Shape::CopiedRemoval),
		long.then_some(Shape::LongGroup),
	]
	.into_iter()
	.flatten()
}

/// Whether a group's first version, `first`, was continued before `handle` was
/// minted.
fn continued_before(oracle: &Oracle, first: u64, handle: u64) -> bool {
	let in_group =
		|of: u64| matches!(oracle.kind(of), Kind::Side { group, .. } if group == first);

	in_group(first)
		&& oracle
			.handles()
			.take_while(|&of| of < handle)
			.any(|of| of != first && in_group(of))
}

fn edited(oracle: &Oracle, handle: u64, edits: &[Edit]) -> StateMap<ShortEventId> {
	edits
		.iter()
		.fold(state_at(oracle, handle), applied)
}

fn state_at(oracle: &Oracle, handle: u64) -> StateMap<ShortEventId> {
	oracle.full(handle).into_iter().collect()
}

fn applied(mut state: StateMap<ShortEventId>, (cell, event): &Edit) -> StateMap<ShortEventId> {
	match event {
		| Some(event) => state.insert(cell.clone(), *event),
		| None => state.remove(cell),
	};

	state
}

fn cells(
	state: &StateMap<ShortEventId>,
) -> impl Iterator<Item = (&TypeStateKey, ShortEventId)> + Send {
	state.iter().map(|(cell, event)| (cell, *event))
}

fn nth<T>(mut items: impl Iterator<Item = T>, index: usize) -> T {
	items
		.nth(index)
		.expect("a draw below the count names an item")
}

fn is_hot((kind, state_key): &TypeStateKey) -> bool {
	kind.to_cow_str() == MEMBER && state_key.as_str() == HOT
}

fn succeeded<T>(result: Result<T>, what: fmt::Arguments<'_>) -> T {
	result.unwrap_or_else(|error| panic!("{what} fails: {error}"))
}

fn refused<T>(result: &Result<T>) -> bool {
	matches!(result, Err(Error::InconsistentRoomState(message, _)) if *message == NO_CHAIN_VERSION)
}
