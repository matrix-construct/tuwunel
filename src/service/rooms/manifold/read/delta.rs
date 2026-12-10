//! Deltas between two versions of one room's state.
//!
//! A delta names the cells whose value differs between the versions. One scan
//! of the room's main rows at both chain anchors reads every cell, with each
//! side endpoint's group laid over its anchor.

#[cfg(test)]
mod tests;

use std::iter::empty;

use futures::{Stream, TryFutureExt, TryStreamExt};
use ruma::RoomId;
use tuwunel_core::{
	Err, Result, implement,
	itertools::{
		Either,
		EitherOrBoth::{self, Both, Left, Right},
		Itertools,
	},
	utils::stream::{IterStream, TryReadyExt},
};
use tuwunel_database::{Interfix, KeyVal, deserialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Entry, key_buf};
use crate::rooms::manifold::{
	At, Service, Version,
	key::{MainKey, Position, RoomPrefix, decode_cell, encoded_cmp},
};

/// A cell whose value differs between the two versions, with its value at
/// `to`, `None` where the cell is absent there.
type Delta = (TypeStateKey, Option<ShortEventId>);

/// A side endpoint's group at its position, in stored order, its rows marking
/// a cell absent included; empty for a chain version.
type Group = Vec<Entry>;

/// A cell's values at the two chain anchors: the higher's then the lower's as
/// read, `from`'s then `to`'s once oriented.
type Pair = (TypeStateKey, Option<ShortEventId>, Option<ShortEventId>);

/// One row of the two-target scan: its cell, position and value.
type Row = (TypeStateKey, u64, Option<ShortEventId>);

/// A cell either group holds, with each group's entry for it, if any.
type Override = (TypeStateKey, Held, Held);

// A group's entry for a cell, when it holds one: `Some(None)` hides the cell.
type Held = Option<Option<ShortEventId>>;

/// The two endpoints' chain anchors, the higher first.
#[derive(Clone, Copy, Debug)]
struct Anchors {
	hi: u64,
	lo: u64,
	from_is_hi: bool,
}

/// The scan keeps its pairs so far, and how many of each group's cells sort
/// before the last row read.
#[derive(Default)]
struct Scanned {
	pairs: Vec<Pair>,
	passed: (usize, usize),
}

/// Streams the cells whose value differs between two versions of one room, by
/// one scan.
///
/// One pass over the room's main rows selects each cell's rows at both chain
/// anchors; each side endpoint's group, read once at its position, wins over
/// its anchor. Items arrive in stored order, each with the value at `to`,
/// `None` where the cell is absent there. Equal versions give nothing.
///
/// # Errors
///
/// Versions of two rooms, a row read that does not decode, or a failed read.
#[implement(Service)]
pub fn delta_scan<'a>(
	&'a self,
	from: &'a Version,
	to: &'a Version,
) -> impl Stream<Item = Result<Delta>> + Send + 'a {
	self.scan_deltas(from, to)
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
}

#[implement(Service)]
async fn scan_deltas(
	&self,
	from: &Version,
	to: &Version,
) -> Result<impl Iterator<Item = Delta> + Send> {
	same_room(from, to)?;

	if from.at == to.at {
		return Ok(Either::Left(empty()));
	}

	let groups = self.groups(from, to).await?;
	let anchors = Anchors::new(from.at, to.at);
	let pairs = self
		.scanned(&from.room_id, anchors, &groups)
		.await?;

	Ok(Either::Right(differences(pairs, groups, anchors.from_is_hi)))
}

fn same_room(from: &Version, to: &Version) -> Result {
	if from.room_id != to.room_id {
		return Err!(Request(InvalidParam("A state delta's versions are in different rooms.")));
	}

	Ok(())
}

#[implement(Service)]
async fn groups(&self, from: &Version, to: &Version) -> Result<(Group, Group)> {
	let from = self.group_at(from).await?;
	let to = self.group_at(to).await?;

	Ok((from, to))
}

#[implement(Service)]
async fn group_at(&self, version: &Version) -> Result<Group> {
	let At::Side { group, position, .. } = version.at else {
		return Ok(Group::new());
	};

	self.group_full(&version.room_id, group, position)
		.try_collect()
		.await
}

#[implement(Anchors)]
fn new(from: At, to: At) -> Self {
	let (from, to) = (from.anchor(), to.anchor());

	Self {
		hi: from.max(to),
		lo: from.min(to),
		from_is_hi: from >= to,
	}
}

/// Pairs each cell's rows at both anchors in one scan of the room.
///
/// Only cells with a row in the span, or held by a group, are kept.
#[implement(Service)]
async fn scanned(
	&self,
	room_id: &RoomId,
	anchors: Anchors,
	groups: &(Group, Group),
) -> Result<impl Iterator<Item = Pair> + Send + use<>> {
	let Anchors { hi, lo, .. } = anchors;
	let prefix = key_buf::<RoomPrefix<'_>>((room_id, Interfix));

	self.db
		.roomcellposition_shorteventid
		.raw_stream_prefix_runs(&prefix, [hi, lo], cell_at)
		.ready_try_fold(Scanned::default(), |scanned, row| Ok(pair_row(scanned, row, lo, groups)))
		.map_ok(|scanned| scanned.pairs.into_iter())
		.await
}

/// Folds one scanned row into the pairs.
///
/// The rows and both groups come in stored order, so each group's cursor only
/// moves forward to the row's cell.
fn pair_row(scanned: Scanned, row: Row, lo: u64, (from, to): &(Group, Group)) -> Scanned {
	let cell = &row.0;
	let (from_passed, to_passed) = scanned.passed;
	let passed = (passed_by(from, from_passed, cell), passed_by(to, to_passed, cell));
	let held = holds(from, passed.0, cell) || holds(to, passed.1, cell);

	Scanned {
		pairs: paired_row(scanned.pairs, row, lo, held),
		passed,
	}
}

fn passed_by(group: &Group, passed: usize, cell: &TypeStateKey) -> usize {
	let more = group
		.iter()
		.skip(passed)
		.take_while(|(held, _)| encoded_cmp(held, cell).is_lt())
		.count();

	passed.saturating_add(more)
}

fn holds(group: &Group, passed: usize, cell: &TypeStateKey) -> bool {
	group
		.get(passed)
		.is_some_and(|(held, _)| encoded_cmp(held, cell).is_eq())
}

/// Takes one scanned row into the pairs, keeping a cell first seen at or below
/// the lower anchor only when a group holds it.
///
/// A run yields its row at the higher anchor, then its row at the lower one
/// when the first is in the span.
fn paired_row(
	mut pairs: Vec<Pair>,
	(cell, position, value): Row,
	lo: u64,
	held: bool,
) -> Vec<Pair> {
	match pairs.last_mut() {
		| Some((last, _, at_lo)) if *last == cell => *at_lo = value,
		| _ if position > lo => pairs.push((cell, value, None)),
		| _ if held => pairs.push((cell, value, value)),
		| _ => {},
	}

	pairs
}

fn cell_at((key, value): KeyVal<'_>) -> Result<Row> {
	let (_, event_type, state_key, Position(position)) = deserialize_key::<MainKey<'_>>(key)?;

	Ok(((event_type.into(), state_key.into()), position, decode_cell(value)?))
}

/// Keeps the cells whose two values differ, with `to`'s.
///
/// Each side's value is its group's entry where the group holds the cell, else
/// its anchor's; a cell no pair names is absent at both anchors.
fn differences<Pairs>(
	pairs: Pairs,
	(from, to): (Group, Group),
	from_is_hi: bool,
) -> impl Iterator<Item = Delta> + Send
where
	Pairs: IntoIterator<Item = Pair>,
	Pairs::IntoIter: Send,
{
	let overrides = from
		.into_iter()
		.merge_join_by(to, |(a, _), (b, _)| encoded_cmp(a, b))
		.map(override_of);

	pairs
		.into_iter()
		.map(move |pair| oriented(pair, from_is_hi))
		.merge_join_by(overrides, |(a, ..), (b, ..)| encoded_cmp(a, b))
		.filter_map(differing)
}

fn override_of(held: EitherOrBoth<Entry, Entry>) -> Override {
	match held {
		| Left((cell, from)) => (cell, Some(from), None),
		| Right((cell, to)) => (cell, None, Some(to)),
		| Both((cell, from), (_, to)) => (cell, Some(from), Some(to)),
	}
}

fn oriented((cell, hi, lo): Pair, from_is_hi: bool) -> Pair {
	if from_is_hi { (cell, hi, lo) } else { (cell, lo, hi) }
}

fn differing(cell: EitherOrBoth<Pair, Override>) -> Option<Delta> {
	let ((cell, from, to), (held_from, held_to)) = match cell {
		| Left(pair) => (pair, (None, None)),
		| Right((cell, from, to)) => ((cell, None, None), (from, to)),
		| Both(pair, (_, from, to)) => (pair, (from, to)),
	};

	let (from, to) = (held_from.unwrap_or(from), held_to.unwrap_or(to));

	from.ne(&to).then_some((cell, to))
}
