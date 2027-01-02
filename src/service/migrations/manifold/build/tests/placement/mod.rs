use std::{collections::BTreeMap, iter::once, ops::Range};

use futures::TryStreamExt;
use ruma::{RoomId, room_id};
use tuwunel_core::{
	Result, implement,
	itertools::{EitherOrBoth, Itertools},
	utils::IterStream,
};

use super::{A, B, C, Cell, chain_rows, placements, recorded, snapshot, unreadable};
use crate::{
	Services,
	migrations::manifold::{
		build::{Built, Head, build_room},
		legacy::{Snapshot, encode::advance},
		sink::{Sink, Stage},
		tests::config,
	},
	rooms::manifold::{At, Version, tests::oracle::Seeded},
	test_utils::{caught, fixture, text},
};

// A snapshot's state as the model holds it: each cell's event.
type State = BTreeMap<Cell, u64>;

// A snapshot's handle and its state's index; an unreadable one has none.
type HistoryEntry = (u64, Option<usize>);

// A model snapshot taken into the chain: its handle and its state.
type Tail<'s> = Option<(u64, &'s State)>;

// Its states are distinct, and its snapshots in handle order.
struct History {
	states: Vec<State>,
	snapshots: Vec<HistoryEntry>,
	pointer: Option<u64>,
}

// Draws a history's states, each step from the readable snapshots before it.
struct Draws {
	seeded: Seeded,
	states: Vec<State>,
	occurrences: Vec<usize>,
	events: u64,
}

const FIRST: u64 = 10;

// Keeps a history's pointer draw apart from its states' draws.
const POINTER_SALT: u64 = 0x5EED;

// Two types, one extending the other, by the empty state key and another.
const CELLS: [Cell; 4] = [A, B, C, ("m.room.member_x", "")];

#[tokio::test]
async fn a_linear_room_writes_one_chain() {
	let snapshots = [
		snapshot(10, [(A, 1), (B, 2)]),
		snapshot(11, [(A, 3), (B, 2)]),
		snapshot(12, [(A, 3), (B, 2), (C, 4)]),
	];

	let (built, sink) = recorded(snapshots, Some(12), 12, 13).await;
	let expected = Built {
		head: Some(Head { version: 12, snapshot: 12 }),
		chain: 3,
		largest: 3,
		current: 3,
		..Built::default()
	};

	let placed = [(10, At::Chain(10)), (11, At::Chain(11)), (12, At::Chain(12))];
	let rows = [(10, B, Some(2)), (10, A, Some(1)), (11, A, Some(3)), (12, C, Some(4))];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &rows[..]),
		"each snapshot is a chain version holding its changes from the one before",
	);
}

#[tokio::test]
async fn equal_snapshots_stay_on_the_chain_and_a_turn_detours() {
	let snapshots = [
		snapshot(10, [(A, 1)]),
		snapshot(11, [(A, 1)]),
		snapshot(12, [(A, 1), (B, 2)]),
		snapshot(13, [(A, 1)]),
	];

	let (built, sink) = recorded(snapshots, Some(13), 13, 14).await;
	let expected = Built {
		head: Some(Head { version: 13, snapshot: 13 }),
		chain: 3,
		detours: 1,
		largest: 2,
		current: 1,
		..Built::default()
	};

	let placed = [
		(10, At::Chain(10)),
		(11, At::Chain(11)),
		(12, At::Side { group: 12, position: 12, anchor: 11 }),
		(13, At::Chain(13)),
	];

	assert_eq!(
		(built, placements(&sink.puts).as_slice(), chain_rows(&sink.puts).as_slice()),
		(Ok(expected), &placed[..], &[(10, A, Some(1))][..]),
		"equal snapshots stay on the chain, and one the next turns from detours",
	);
}

#[tokio::test]
async fn seeded_histories_place_as_the_model_does() {
	for seed in 0..40 {
		let history = seeded(seed, 30);
		let ceiling = last_handle(&history);
		let next = ceiling.saturating_add(1);
		let (built, sink) = recorded(snapshots(&history), history.pointer, ceiling, next).await;
		let model = form_d(&history);
		let placed = placements(&sink.puts);

		// A copy of the pointer's state is written last, above the ceiling.
		let split = placed
			.split_at_checked(model.len())
			.map(|(placed, copies)| (placed, copies.iter().all(|&(handle, _)| handle > ceiling)));

		assert_eq!(
			(built.map(drop), split),
			(Ok(()), Some((model.as_slice(), true))),
			"seed {seed}: each snapshot is placed as form D places it",
		);
	}
}

#[tokio::test]
async fn unreadable_snapshots_are_passed_over() {
	let snapshots = [
		snapshot(10, [(A, 1)]),
		unreadable(11),
		snapshot(12, [(A, 1), (B, 2)]),
		snapshot(13, [(A, 1)]),
	];

	let (built, sink) = recorded(snapshots, None, 13, 14).await;
	let expected = Built {
		head: Some(Head { version: 13, snapshot: 13 }),
		chain: 2,
		detours: 1,
		unreadable: 1,
		largest: 2,
		..Built::default()
	};

	let placed = [
		(10, At::Chain(10)),
		(12, At::Side { group: 12, position: 12, anchor: 10 }),
		(13, At::Chain(13)),
	];

	assert_eq!(
		(built, placements(&sink.puts).as_slice()),
		(Ok(expected), &placed[..]),
		"an unreadable snapshot gets no version and anchors nothing",
	);

	let snapshots = [
		snapshot(10, [(A, 1), (B, 2)]),
		snapshot(11, [(A, 1)]),
		unreadable(12),
		snapshot(13, [(A, 1), (B, 2)]),
	];

	let (built, sink) = recorded(snapshots, None, 13, 14).await;
	let placed = [
		(10, At::Chain(10)),
		(11, At::Side { group: 11, position: 11, anchor: 10 }),
		(13, At::Chain(13)),
	];

	assert_eq!(
		(built.map(drop), placements(&sink.puts).as_slice()),
		(Ok(()), &placed[..]),
		"an unreadable snapshot is never the state the one before it is weighed against",
	);
}

#[tokio::test]
async fn a_staged_room_reads_as_its_snapshots() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!r:x");
	let history = seeded(7, 40);
	let ceiling = last_handle(&history);

	advance(services, ceiling);

	let built = caught(staged(services, room_id, &history, ceiling)).await;

	assert_eq!(built.map(drop), Ok(()), "the room builds and its rows are written");

	let placed: BTreeMap<_, _> = form_d(&history).into_iter().collect();

	for (handle, state) in history.entries() {
		let version = placed
			.get(&handle)
			.map(|&at| Version { room_id: room_id.to_owned(), at });

		let resolved = text(services.manifold.resolve(handle).await);

		assert_eq!(resolved.as_ref(), Ok(&version), "{handle} resolves to its placement");

		let Some(version) = version else {
			continue;
		};

		let cells = services
			.manifold
			.version_full(&version)
			.try_collect()
			.await;

		let expected = state.and_then(|state| snapshot_of(handle, state).state);

		assert_eq!(text(cells).map(Some), Ok(expected), "{handle} reads as its snapshot");
	}

	Ok(())
}

async fn staged(
	services: &Services,
	room_id: &RoomId,
	history: &History,
	ceiling: u64,
) -> Result<Built> {
	let mut stage = Stage::new(services);
	let built = build_room(
		room_id,
		snapshots(history).map(Ok).stream(),
		history.pointer,
		None,
		ceiling,
		&mut stage,
	)
	.await?;

	stage.room_done()?;

	Ok(built)
}

/// Places a history's snapshots as the lifecycle model's form D does, keeping
/// equal snapshots on the chain and passing over unreadable ones.
///
/// A snapshot detours from the chain's tail when the next readable snapshot,
/// or the pointer's state after the last, differs from the tail in strictly
/// fewer cells than from it.
fn form_d(history: &History) -> Vec<(u64, At)> {
	let readable = history
		.entries()
		.filter_map(|(handle, state)| state.map(|state| (handle, state)));

	let pointer_state = history
		.pointer
		.and_then(|pointer| {
			readable
				.clone()
				.find(|&(handle, _)| handle == pointer)
		})
		.map(|(_, state)| state);

	readable
		.map(Some)
		.chain(once(None))
		.tuple_windows()
		.filter_map(|(current, next)| current.map(|current| (current, next)))
		.scan(None, |tail, ((handle, state), next)| {
			let next = next.map(|(_, next)| next).or(pointer_state);
			let (at, next_tail) = modelled(*tail, handle, state, next);

			*tail = next_tail;

			Some((handle, at))
		})
		.collect()
}

// Only a snapshot placed on the chain moves the model's tail.
fn modelled<'s>(
	tail: Tail<'s>,
	handle: u64,
	state: &'s State,
	next: Option<&State>,
) -> (At, Tail<'s>) {
	match tail {
		| Some((anchor, tail_state))
			if next.is_some_and(|next| diff(tail_state, next) < diff(state, next)) =>
			(At::Side { group: handle, position: handle, anchor }, tail),
		| _ => (At::Chain(handle), Some((handle, state))),
	}
}

// The cells whose events differ between two states, a cell one lacks included.
fn diff(a: &State, b: &State) -> usize {
	a.iter()
		.merge_join_by(b, |(cell, _), (other, _)| cell.cmp(other))
		.filter(|pair| match pair {
			| EitherOrBoth::Both((_, was), (_, now)) => was != now,
			| EitherOrBoth::Left(_) | EitherOrBoth::Right(_) => true,
		})
		.count()
}

/// Draws a history of `count` snapshots at every handle from `FIRST`, and a
/// pointer at one of them or none.
///
/// Each step edits the last state, returns to an earlier one, or draws a fresh
/// one; each snapshot has a one-in-eight chance of not reading.
fn seeded(seed: u64, count: u64) -> History {
	let draws = Draws {
		seeded: Seeded::new(seed),
		states: Vec::new(),
		occurrences: Vec::new(),
		events: 0,
	};

	let (draws, snapshots) = drawn(draws, FIRST..FIRST.saturating_add(count));
	let pick =
		Seeded::new(seed.wrapping_add(POINTER_SALT)).below(snapshots.len().saturating_add(1));

	let pointer = snapshots.get(pick).map(|&(handle, _)| handle);

	History { states: draws.states, snapshots, pointer }
}

fn drawn(mut draws: Draws, handles: Range<u64>) -> (Draws, Vec<HistoryEntry>) {
	let snapshots = handles
		.map(|handle| (handle, draws.draw()))
		.collect();

	(draws, snapshots)
}

#[implement(History)]
fn entries(&self) -> impl Iterator<Item = (u64, Option<&State>)> + Clone + Send {
	self.snapshots
		.iter()
		.map(|&(handle, index)| (handle, index.map(|index| &self.states[index])))
}

#[implement(Draws)]
fn draw(&mut self) -> Option<usize> {
	self.seeded
		.below(8)
		.ne(&0)
		.then(|| self.readable())
}

#[implement(Draws)]
fn readable(&mut self) -> usize {
	let index = match (self.occurrences.last().copied(), self.seeded.below(3)) {
		| (Some(_), 1) => self.occurrences[self.seeded.below(self.occurrences.len())],
		| (Some(last), 0) => {
			let edited = self.edited(last);

			self.interned(edited)
		},
		| _ => {
			let fresh = self.fresh();

			self.interned(fresh)
		},
	};

	self.occurrences.push(index);

	index
}

#[implement(Draws)]
fn edited(&mut self, last: usize) -> State {
	let cell = CELLS[self.seeded.below(CELLS.len())];
	let set = self.seeded.below(2) == 0;
	let event = self.event();

	self.states[last]
		.iter()
		.filter(|&(&other, _)| other != cell)
		.map(|(&cell, &event)| (cell, event))
		.chain(set.then_some((cell, event)))
		.collect()
}

#[implement(Draws)]
fn fresh(&mut self) -> State {
	let included = CELLS.map(|_| self.seeded.below(2) == 0);

	CELLS
		.into_iter()
		.zip(included)
		.filter(|&(_, included)| included)
		.map(|(cell, _)| (cell, self.event()))
		.collect()
}

#[implement(Draws)]
fn interned(&mut self, state: State) -> usize {
	self.states
		.iter()
		.position(|drawn| *drawn == state)
		.unwrap_or_else(|| {
			self.states.push(state);
			self.states.len().saturating_sub(1)
		})
}

#[implement(Draws)]
fn event(&mut self) -> u64 {
	self.events = self.events.saturating_add(1);
	self.events
}

fn snapshots(history: &History) -> impl Iterator<Item = Snapshot> + Send + '_ {
	history.entries().map(|(handle, state)| {
		state.map_or_else(|| unreadable(handle), |state| snapshot_of(handle, state))
	})
}

fn snapshot_of(handle: u64, state: &State) -> Snapshot {
	snapshot(handle, state.iter().map(|(&cell, &event)| (cell, event)))
}

fn last_handle(history: &History) -> u64 {
	history
		.snapshots
		.last()
		.map_or(FIRST, |&(handle, _)| handle)
}
