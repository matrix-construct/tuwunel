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

use std::{fmt, sync::Arc};

use futures::StreamExt;
use ruma::{OwnedEventId, RoomId, room_id};
use tuwunel_core::{Result, config::Figment, implement, itertools::Itertools, utils::IterStream};
use tuwunel_matrix::{ShortEventId, TypeStateKey, room::state::resolution::StateMap};

use super::oracle::{Edit, Oracle, Seeded, TYPES, cell};
use crate::{Services, rooms::manifold::Prev, test_utils::fixture};

const META: &str = "shortstatehash_statemeta";

const CREATE: &str = "m.room.create";
const MEMBER: &str = TYPES[0];
const HOT: &str = "a";

const ROUNDS: usize = 150;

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

impl fmt::Display for Step {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "seed {}, step {}", self.seed, self.step)
	}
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

fn succeeded<T>(result: Result<T>, what: fmt::Arguments<'_>) -> T {
	result.unwrap_or_else(|error| panic!("{what} fails: {error}"))
}
