//! An in-memory model of one room's state versions.
//!
//! Each version keeps its whole state beside the rows that write it, and reads
//! answer from the state alone, so a manifold read is never checked against the
//! rows it reads.

use std::collections::BTreeMap;

use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::{implement, itertools::Itertools};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use crate::rooms::manifold::{key::encoded_cmp, meta::Kind};

/// A cell and the value a version gives it, `None` removing it.
pub(crate) type Edit = (TypeStateKey, Option<ShortEventId>);

type State = BTreeMap<TypeStateKey, ShortEventId>;

/// The event types random histories draw from.
///
/// The second extends the first, so the first's cells sort after the second's.
pub(crate) const TYPES: [&str; 3] = ["m.room.member", "m.room.member_x", "m.room.name"];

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

#[implement(Oracle)]
pub(crate) fn new(room_id: &RoomId) -> Self {
	Self {
		room_id: room_id.to_owned(),
		versions: BTreeMap::new(),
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
pub(crate) fn rows(&self, handle: u64) -> &[Edit] { &self.version(handle).rows }

#[implement(Oracle)]
#[inline]
pub(crate) fn index(&self, handle: u64) -> Index { self.version(handle).index }

pub(crate) fn set(kind: &str, state_key: &str, event: ShortEventId) -> Edit {
	(cell(kind, state_key), Some(event))
}

pub(crate) fn unset(kind: &str, state_key: &str) -> Edit { (cell(kind, state_key), None) }

pub(crate) fn cell(kind: &str, state_key: &str) -> TypeStateKey {
	(kind.into(), state_key.into())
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
