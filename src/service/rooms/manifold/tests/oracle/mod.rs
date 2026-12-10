//! An in-memory model of one room's state versions.
//!
//! Each version keeps its whole state beside the rows that write it, and reads
//! answer from the state alone, so a manifold read is never checked against the
//! rows it reads.

use std::{
	collections::BTreeMap,
	iter::{repeat_with, successors},
};

use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::{implement, itertools::Itertools, utils::BoolExt};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use crate::rooms::manifold::{At, key::encoded_cmp, meta::Kind};

/// A cell and the value a version gives it, `None` removing it.
pub(crate) type Edit = (TypeStateKey, Option<ShortEventId>);

type State = BTreeMap<TypeStateKey, ShortEventId>;

type Rows = BTreeMap<TypeStateKey, Option<ShortEventId>>;

/// The event types random histories draw from.
///
/// The second extends the first, so the first's cells sort after the second's.
pub(crate) const TYPES: [&str; 3] = ["m.room.member", "m.room.member_x", "m.room.name"];

/// The state keys random histories draw from.
///
/// The empty key sorts last within its type, and `a` after its extension `aa`.
pub(crate) const STATE_KEYS: [&str; 4] = ["", "a", "aa", "b"];

const GENESIS_EDITS: usize = 3;

// Ten outcomes of a draw add a chain version, seven a side version, then one
// each a dense, an empty and a removing chain version.
const DRAWS: usize = 20;

/// A chain version's index row as the oracle writes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Index {
	/// The row names the cells the version changed.
	Sparse,

	/// The row is empty: the version may have changed any cell.
	Dense,
}

/// The state versions of one room.
///
/// A handle is the position its version was minted at, and every version is
/// minted after the ones before it.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Oracle {
	room_id: OwnedRoomId,
	versions: BTreeMap<u64, Version>,
	tails: BTreeMap<u64, u64>,
	chain: Option<u64>,
}

#[derive(Debug, Eq, PartialEq)]
struct Version {
	kind: Kind,
	parent: Option<u64>,
	state: State,
	rows: Vec<Edit>,
	index: Index,
}

/// A splitmix64 generator.
///
/// A seeded history replays identically on any platform and after any
/// dependency bump.
pub(crate) struct Seeded(u64);

struct History {
	oracle: Oracle,
	seeded: Seeded,
	events: ShortEventId,
}

/// Draws a history of up to `versions` versions at every second position from
/// `first`.
///
/// The same seed draws the same history. Drawing stops early only when the
/// next position would pass `u64::MAX`.
#[implement(Oracle)]
pub(crate) fn random(room_id: &RoomId, first: u64, seed: u64, versions: usize) -> Self {
	let history = History {
		oracle: Self::new(room_id),
		seeded: Seeded(seed),
		events: 0,
	};

	successors(Some(first), |position| position.checked_add(2))
		.take(versions)
		.fold(history, History::step)
		.oracle
}

#[implement(Oracle)]
pub(crate) fn new(room_id: &RoomId) -> Self {
	Self {
		room_id: room_id.to_owned(),
		versions: BTreeMap::new(),
		tails: BTreeMap::new(),
		chain: None,
	}
}

/// Adds a chain version over the last one, its index row naming the cells it
/// changed.
///
/// Returns its handle, `position`.
#[implement(Oracle)]
pub(crate) fn chain(&mut self, position: u64, edits: &[Edit]) -> u64 {
	self.append(position, edits, Index::Sparse)
}

/// Adds a chain version over the last one, its index row dense.
///
/// Returns its handle, `position`. A delta over a dense version cannot learn
/// from its index row which cells it changed.
#[implement(Oracle)]
pub(crate) fn dense(&mut self, position: u64, edits: &[Edit]) -> u64 {
	self.append(position, edits, Index::Dense)
}

/// Adds a side version over `parent`, or answers `parent` when the edits
/// change nothing there.
///
/// Over a chain version it starts a group; over its group's tail it continues
/// the group; over any other side version it starts a group that restates the
/// parent's group up to the parent, anchored where that group is.
#[implement(Oracle)]
pub(crate) fn side(&mut self, position: u64, parent: u64, edits: &[Edit]) -> u64 {
	let (state, own) = applied(&self.version(parent).state, edits);

	if own.is_empty() {
		return parent;
	}

	let (kind, rows) = match self.kind(parent) {
		| Kind::Chain => (Kind::Side { group: position, anchor: parent }, own),
		| Kind::Side { group, anchor } if self.tail(group) == parent => {
			self.tails.insert(group, position);
			(Kind::Side { group, anchor }, own)
		},
		| Kind::Side { group, anchor } => {
			let rows = self.restated(group, parent, own);

			(Kind::Side { group: position, anchor }, rows)
		},
	};

	self.mint(position, Version {
		kind,
		parent: Some(parent),
		state,
		rows,
		index: Index::Sparse,
	})
}

#[implement(Oracle)]
pub(crate) fn get(&self, handle: u64, kind: &str, state_key: &str) -> Option<ShortEventId> {
	self.version(handle)
		.state
		.get(&cell(kind, state_key))
		.copied()
}

/// Lists the state keys present in one type at a version, in stored order.
#[implement(Oracle)]
pub(crate) fn of_type(&self, handle: u64, kind: &str) -> Vec<(StateKey, ShortEventId)> {
	self.full(handle)
		.into_iter()
		.filter(|((event_type, _), _)| event_type.to_cow_str().eq(&kind))
		.map(|((_, state_key), event)| (state_key, event))
		.collect()
}

/// Lists the cells present at a version, in stored order.
#[implement(Oracle)]
pub(crate) fn full(&self, handle: u64) -> Vec<(TypeStateKey, ShortEventId)> {
	self.version(handle)
		.state
		.iter()
		.map(|(cell, event)| (cell.clone(), *event))
		.sorted_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.collect()
}

/// Lists the cells whose values differ between two versions, in stored order.
///
/// Each carries its value at `to`, `None` where `to` lacks the cell.
#[implement(Oracle)]
pub(crate) fn delta(&self, from: u64, to: u64) -> Vec<Edit> {
	let (from, to) = (&self.version(from).state, &self.version(to).state);

	from.keys()
		.chain(to.keys())
		.sorted_by(|a, b| encoded_cmp(a, b))
		.dedup()
		.filter_map(|cell| changed(from, to, cell))
		.collect()
}

/// Finds the newest chain version at or before a position.
///
/// `None` before the room's first chain version; side versions never answer.
#[implement(Oracle)]
pub(crate) fn chain_at(&self, position: u64) -> Option<u64> {
	self.versions
		.range(..=position)
		.rev()
		.find(|(_, version)| version.kind == Kind::Chain)
		.map(|(handle, _)| *handle)
}

#[implement(Oracle)]
#[inline]
pub(crate) fn handles(&self) -> impl Iterator<Item = u64> + '_ { self.versions.keys().copied() }

/// Returns where a version's rows are expected to sit.
///
/// The oracle derives the place from its own history, independently of the
/// manifold's resolution of the handle.
#[implement(Oracle)]
pub(crate) fn at(&self, handle: u64) -> At {
	match self.kind(handle) {
		| Kind::Chain => At::Chain(handle),
		| Kind::Side { group, anchor } => At::Side { group, position: handle, anchor },
	}
}

#[implement(Oracle)]
#[inline]
pub(crate) fn kind(&self, handle: u64) -> Kind { self.version(handle).kind }

/// Returns the version a version was minted over.
///
/// `None` for the room's first chain version.
#[implement(Oracle)]
#[inline]
pub(crate) fn parent(&self, handle: u64) -> Option<u64> { self.version(handle).parent }

#[implement(Oracle)]
#[inline]
pub(crate) fn rows(&self, handle: u64) -> &[Edit] { &self.version(handle).rows }

#[implement(Oracle)]
#[inline]
pub(crate) fn index(&self, handle: u64) -> Index { self.version(handle).index }

/// Lists each continued group with its tail.
///
/// A group that was never continued is its own tail and is not listed.
#[implement(Oracle)]
pub(crate) fn tails(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
	self.tails
		.iter()
		.map(|(&group, &tail)| (group, tail))
}

#[implement(Oracle)]
#[inline]
pub(crate) fn room_id(&self) -> &RoomId { &self.room_id }

pub(crate) fn set(kind: &str, state_key: &str, event: ShortEventId) -> Edit {
	(cell(kind, state_key), Some(event))
}

pub(crate) fn unset(kind: &str, state_key: &str) -> Edit { (cell(kind, state_key), None) }

pub(crate) fn cell(kind: &str, state_key: &str) -> TypeStateKey {
	(kind.into(), state_key.into())
}

/// Starts a generator at a seed.
///
/// The same seed and the same sequence of bounds draw the same numbers.
#[implement(Seeded)]
pub(crate) const fn new(seed: u64) -> Self { Self(seed) }

/// Draws a number below a bound above zero.
///
/// # Panics
///
/// A bound of zero.
#[implement(Seeded)]
pub(crate) fn below(&mut self, bound: usize) -> usize {
	let bound = u64::try_from(bound).expect("a usize bound fits in u64");
	let drawn = self
		.next()
		.checked_rem(bound)
		.expect("a draw needs a bound above zero");

	usize::try_from(drawn).expect("a draw below a usize bound fits in usize")
}

#[implement(Seeded)]
pub(crate) fn next(&mut self) -> u64 {
	self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);

	let mixed = (self.0 ^ self.0.wrapping_shr(30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
	let mixed = (mixed ^ mixed.wrapping_shr(27)).wrapping_mul(0x94D0_49BB_1331_11EB);

	mixed ^ mixed.wrapping_shr(31)
}

#[implement(Oracle)]
fn append(&mut self, position: u64, edits: &[Edit], index: Index) -> u64 {
	let parent = self.chain;
	let base = parent.map(|parent| &self.version(parent).state);
	let (state, rows) = applied(base.unwrap_or(&State::new()), edits);

	self.chain = Some(position);
	self.mint(position, Version {
		kind: Kind::Chain,
		parent,
		state,
		rows,
		index,
	})
}

#[implement(Oracle)]
fn version(&self, handle: u64) -> &Version {
	self.versions
		.get(&handle)
		.expect("the oracle holds the version")
}

#[implement(Oracle)]
fn tail(&self, group: u64) -> u64 { self.tails.get(&group).copied().unwrap_or(group) }

/// Returns the rows of a group that restates `group` up to `parent`, then
/// applies `own`.
///
/// Per cell the newest row wins, so an `own` row replaces the group's.
#[implement(Oracle)]
fn restated(&self, group: u64, parent: u64, own: Vec<Edit>) -> Vec<Edit> {
	self.versions
		.range(..=parent)
		.filter(
			|(_, version)| matches!(version.kind, Kind::Side { group: of, .. } if of == group),
		)
		.flat_map(|(_, version)| version.rows.iter().cloned())
		.chain(own)
		.fold(Rows::new(), newest)
		.into_iter()
		.sorted_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.collect()
}

#[implement(Oracle)]
fn mint(&mut self, position: u64, version: Version) -> u64 {
	let after_every_version = self
		.versions
		.last_key_value()
		.is_none_or(|(last, _)| *last < position);

	assert!(after_every_version, "version {position} is minted after every earlier one");
	self.versions.insert(position, version);
	position
}

/// Applies edits in order to a base state and returns the resulting state.
///
/// The rows returned hold each edited cell whose final value differs from its
/// base value, once, in stored order.
fn applied(base: &State, edits: &[Edit]) -> (State, Vec<Edit>) {
	let state = edits.iter().fold(base.clone(), edited);
	let rows = edits
		.iter()
		.map(|(cell, _)| cell)
		.sorted_by(|a, b| encoded_cmp(a, b))
		.dedup()
		.filter_map(|cell| changed(base, &state, cell))
		.collect();

	(state, rows)
}

fn edited(mut state: State, (cell, event): &Edit) -> State {
	match event {
		| Some(event) => state.insert(cell.clone(), *event),
		| None => state.remove(cell),
	};

	state
}

/// Returns the cell's value in `to` when it differs from its value in `from`.
fn changed(from: &State, to: &State, cell: &TypeStateKey) -> Option<Edit> {
	let event = to.get(cell).copied();
	let differs = from.get(cell).copied() != event;

	differs.then(|| (cell.clone(), event))
}

fn newest(mut rows: Rows, (cell, event): Edit) -> Rows {
	rows.insert(cell, event);
	rows
}

/// Draws the version at `position` and adds it to the history.
///
/// The first version is a chain version with three edits; each later one
/// draws its shape first, then its parent and edits as that shape needs.
#[implement(History)]
fn step(mut self, position: u64) -> Self {
	let draw = self
		.oracle
		.chain
		.map(|_| self.seeded.below(DRAWS));

	match draw {
		| Some(18) => self.oracle.chain(position, &[]),
		| None => {
			let edits = self.edits(GENESIS_EDITS);

			self.oracle.chain(position, &edits)
		},
		| Some(0..=9) => {
			let edits = self.drawn_edits();

			self.oracle.chain(position, &edits)
		},
		| Some(10..=16) => {
			let parent = self.drawn_handle();
			let edits = self.drawn_edits();

			self.oracle.side(position, parent, &edits)
		},
		| Some(17) => {
			let edits = self.drawn_edits();

			self.oracle.dense(position, &edits)
		},
		| Some(_) => {
			let edits = self.removal();

			self.oracle.chain(position, &edits)
		},
	};

	self
}

#[implement(History)]
fn edits(&mut self, count: usize) -> Vec<Edit> {
	repeat_with(|| self.edit()).take(count).collect()
}

#[implement(History)]
fn drawn_edits(&mut self) -> Vec<Edit> {
	let count = self.seeded.below(3).saturating_add(1);

	self.edits(count)
}

#[implement(History)]
fn drawn_handle(&mut self) -> u64 {
	let drawn = self.seeded.below(self.oracle.versions.len());

	self.oracle
		.handles()
		.nth(drawn)
		.expect("a draw below the count names a version")
}

/// Returns an edit removing one cell present at the last chain version.
///
/// Returns no edit when no cell is present.
#[implement(History)]
fn removal(&mut self) -> Vec<Edit> {
	let chain = self
		.oracle
		.chain
		.expect("the first version is a chain version");

	let present = self.oracle.full(chain);
	let removed = present
		.is_empty()
		.is_false()
		.then(|| self.seeded.below(present.len()));

	removed
		.and_then(|drawn| present.into_iter().nth(drawn))
		.map(|(cell, _)| (cell, None))
		.into_iter()
		.collect()
}

#[implement(History)]
fn edit(&mut self) -> Edit {
	let kind = TYPES[self.seeded.below(TYPES.len())];
	let state_key = STATE_KEYS[self.seeded.below(STATE_KEYS.len())];
	let present = self.seeded.below(4) != 0;
	let event = present.then(|| self.event());

	(cell(kind, state_key), event)
}

#[implement(History)]
fn event(&mut self) -> ShortEventId {
	self.events = self.events.saturating_add(1);
	self.events
}
