//! A seeded workload writes one room's state through the chain writers,
//! mirroring each write into an oracle.
//!
//! After each step every version resolves and reads its full state as the
//! oracle says, and the room's pointer has only risen.

mod chain;
mod checks;
mod draw;

use std::{fmt, sync::Arc};

use futures::StreamExt;
use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment, implement, utils::IterStream};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::oracle::{Oracle, Seeded, TYPES, cell};
use crate::{Services, test_utils::fixture};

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
}

/// A workload's seed and the step it is at, which replay a failure.
#[derive(Clone, Copy, Debug)]
struct Step {
	seed: u64,
	step: u64,
}

/// One write a step draws, with the events and versions it names.
#[derive(Debug)]
enum Op {
	/// An event's cell on the chain.
	Cell(TypeStateKey, ShortEventId),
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

	(0..ROUNDS)
		.stream()
		.fold((first, second), async |(first, second), _| {
			let first = first.run(1).await;
			let second = second.run(1).await;

			(first, second)
		})
		.await;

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

#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn step(self) -> Self {
	let (tail, last) = (self.tail(), self.last());
	let (workload, op) = self.drawn();
	let workload = workload.wrote(op).await;

	workload.checked(tail, last).await;
	workload.stepped()
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn wrote(self, op: Op) -> Self {
	let Op::Cell(cell, event) = op;

	self.cell(cell, event).await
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

impl fmt::Display for Step {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "seed {}, step {}", self.seed, self.step)
	}
}

fn succeeded<T>(result: Result<T>, what: fmt::Arguments<'_>) -> T {
	result.unwrap_or_else(|error| panic!("{what} fails: {error}"))
}
