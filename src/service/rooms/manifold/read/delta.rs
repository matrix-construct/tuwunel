//! Deltas between two versions of one room's state.
//!
//! A delta names the cells whose value differs between the versions. The index
//! rows between the two chain anchors name the cells the chain changed there,
//! and each side endpoint's group names its own; one merge read takes those
//! cells at both anchors. Where the index cannot bound the work, one scan of
//! the room's main rows at both anchors reads every cell instead.

#[cfg(test)]
mod tests;

use std::iter::empty;

use futures::{Stream, TryFutureExt, TryStreamExt};
use ruma::RoomId;
use tuwunel_core::{
	Err, Error, Result, debug, implement,
	itertools::{
		Either,
		EitherOrBoth::{self, Both, Left, Right},
		Itertools,
	},
	utils::stream::{IterStream, TryReadyExt},
};
use tuwunel_database::{Interfix, KeyVal, deserialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Entry, RunHead, key_buf, row_value};
use crate::rooms::manifold::{
	At, Service, Version,
	index::Changed,
	key::{IndexKey, MainKey, Position, RoomPrefix, decode_cell, encoded_cmp},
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

/// The index walk gives its cost, and the candidates unless the read falls
/// back to the scan.
type Indexed = (Cost, Option<Vec<TypeStateKey>>);

/// Most work one delta read charges before it falls back to the scan: index
/// rows visited, entries decoded and cells either group holds.
///
/// A starting value, to be set from measurements of real stores.
pub(crate) const DELTA_BUDGET: usize = 4_096;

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

/// What a delta read cost, logged once per read that succeeds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Cost {
	span: u64,
	rows: usize,
	charge: usize,
	candidates: usize,
	fallback: bool,
}

/// The index walk's progress: the cells it named, the rows it visited, and
/// its charge, which counts those rows, each entry decoded and the groups'
/// cells.
struct Walk {
	cells: Vec<TypeStateKey>,
	rows: usize,
	charge: usize,
	dense: bool,
}

/// Why the index walk stopped before its span ended.
enum Halt {
	/// A dense row, or a charge past the budget.
	Spent(Walk),

	/// A row that failed to read or decode.
	Failed(Error),
}

/// Streams the cells whose value differs between two versions of one room.
///
/// Equal versions give nothing. Otherwise the candidates are the cells the
/// index names for the chain positions between the two anchors, plus every cell
/// either side endpoint's group holds, read with one merge read at both
/// anchors. A dense index row, or more work than a fixed budget allows, falls
/// back to one scan of the room at both anchors. Items arrive in stored order,
/// each with the value at `to`, `None` where the cell is absent there.
///
/// # Errors
///
/// Versions of two rooms, a row read that does not decode, or a failed read.
#[implement(Service)]
pub fn delta<'a>(
	&'a self,
	from: &'a Version,
	to: &'a Version,
) -> impl Stream<Item = Result<Delta>> + Send + 'a {
	self.delta_cells(from, to)
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
}

/// Reads the cells whose value differs between two versions of one room, all
/// before the first is given.
///
/// They are the items of [`Self::delta`], in its order, and borrow neither
/// version.
///
/// # Errors
///
/// Versions of two rooms, a row read that does not decode, or a failed read.
#[implement(Service)]
pub async fn delta_cells(
	&self,
	from: &Version,
	to: &Version,
) -> Result<impl Iterator<Item = Delta> + Send + use<>> {
	let (cost, deltas) = self.delta_costed(from, to, DELTA_BUDGET).await?;

	let Cost { span, rows, charge, candidates, fallback } = cost;

	debug!(span, rows, charge, candidates, fallback, "Read a state delta.");

	Ok(deltas)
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
async fn delta_costed(
	&self,
	from: &Version,
	to: &Version,
	budget: usize,
) -> Result<(Cost, impl Iterator<Item = Delta> + Send + use<>)> {
	same_room(from, to)?;

	if from.at == to.at {
		return Ok((Cost::default(), Either::Left(empty())));
	}

	let room_id = &from.room_id;
	let groups = self.groups(from, to).await?;
	let anchors = Anchors::new(from.at, to.at);
	let (cost, candidates) = self
		.indexed(room_id, anchors, &groups, budget)
		.await?;

	let pairs = match candidates {
		| Some(candidates) => Either::Left(self.paired(room_id, anchors, candidates).await?),
		| None => Either::Right(self.scanned(room_id, anchors, &groups).await?),
	};

	Ok((cost, Either::Right(differences(pairs, groups, anchors.from_is_hi))))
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

/// Returns the cost and the candidates, or the cost alone when the read falls
/// back to the scan.
///
/// The groups' cells are charged first, then each index row of the span and
/// each entry it names. The walk stops at a dense row or once the charge passes
/// the budget, and reads no row after it.
#[implement(Service)]
async fn indexed(
	&self,
	room_id: &RoomId,
	anchors: Anchors,
	groups: &(Group, Group),
	budget: usize,
) -> Result<Indexed> {
	let Anchors { hi, lo, .. } = anchors;
	let (from, to) = groups;
	let start = Walk {
		cells: Vec::new(),
		rows: 0,
		charge: from.len().saturating_add(to.len()),
		dense: false,
	};

	let walk = if lo < hi && !start.spent(budget) {
		self.walk_index(room_id, anchors, start, budget)
			.await?
	} else {
		start
	};

	let cost = Cost {
		span: hi.saturating_sub(lo),
		rows: walk.rows,
		charge: walk.charge,
		candidates: 0,
		fallback: walk.spent(budget),
	};

	if cost.fallback {
		return Ok((cost, None));
	}

	let held = from.iter().chain(to).map(|(cell, _)| cell);
	let candidates = sorted_candidates(walk.cells, held);
	let cost = Cost { candidates: candidates.len(), ..cost };

	Ok((cost, Some(candidates)))
}

#[implement(Walk)]
fn spent(&self, budget: usize) -> bool { self.dense || self.charge > budget }

/// Walks the span's index rows down from the higher anchor until they leave
/// the span or the walk is spent.
///
/// The fold halts on the row that spends the walk, so no later row is read.
/// The caller has already charged the groups' cells and checked that the
/// charge is within the budget.
#[implement(Service)]
async fn walk_index(
	&self,
	room_id: &RoomId,
	anchors: Anchors,
	start: Walk,
	budget: usize,
) -> Result<Walk> {
	let prefix = key_buf::<RoomPrefix<'_>>((room_id, Interfix));
	let from = key_buf::<IndexKey<'_>>((room_id, Position(anchors.hi)));

	self.db
		.roomposition_changedcells
		.raw_stream_from(&from)
		.ready_try_take_while(|&(key, _)| in_span(key, &prefix, anchors.lo))
		.map_err(Halt::Failed)
		.ready_try_fold(start, |walk, (_, value)| step(walk, value, budget))
		.await
		.or_else(Halt::into_result)
}

fn in_span(key: &[u8], prefix: &[u8], lo: u64) -> Result<bool> {
	if !key.starts_with(prefix) {
		return Ok(false);
	}

	let (_, Position(position)) = deserialize_key::<IndexKey<'_>>(key)?;

	Ok(position > lo)
}

fn step(walk: Walk, value: &[u8], budget: usize) -> Result<Walk, Halt> {
	let walk = walk_row(walk, value, budget).map_err(Halt::Failed)?;

	if walk.spent(budget) {
		Err(Halt::Spent(walk))
	} else {
		Ok(walk)
	}
}

/// Charges one index row and decodes it unless the charge is past the budget.
///
/// A sparse row's entries are decoded only until the charge passes the
/// budget, each owned before the cursor moves.
fn walk_row(walk: Walk, value: &[u8], budget: usize) -> Result<Walk> {
	let walk = Walk {
		rows: walk.rows.saturating_add(1),
		charge: walk.charge.saturating_add(1),
		..walk
	};

	if walk.charge > budget {
		return Ok(walk);
	}

	match Changed::decode(value)? {
		| Changed::Dense => Ok(Walk { dense: true, ..walk }),
		| Changed::Sparse(cells) => {
			let limit = budget
				.saturating_sub(walk.charge)
				.saturating_add(1);

			cells.take(limit).try_fold(walk, |walk, entry| {
				let (kind, state_key) = entry?;

				Ok(charged(walk, kind, state_key, budget))
			})
		},
	}
}

fn charged(mut walk: Walk, kind: &str, state_key: &str, budget: usize) -> Walk {
	walk.charge = walk.charge.saturating_add(1);
	if walk.charge <= budget {
		walk.cells.push((kind.into(), state_key.into()));
	}

	walk
}

#[implement(Halt)]
fn into_result(self) -> Result<Walk> {
	match self {
		| Self::Spent(walk) => Ok(walk),
		| Self::Failed(error) => Err(error),
	}
}

/// Merges the walk's cells with the groups' into stored order, each once.
///
/// The merge read's cursor only moves forward, so its keys must come in stored
/// order.
fn sorted_candidates<'a, Held>(mut cells: Vec<TypeStateKey>, held: Held) -> Vec<TypeStateKey>
where
	Held: Iterator<Item = &'a TypeStateKey>,
{
	cells.extend(held.cloned());
	cells.sort_unstable_by(encoded_cmp);
	cells.dedup();
	cells
}

/// Reads each candidate at the higher anchor, then at the lower when the two
/// differ, in one merge read.
///
/// The merge read's cursor only moves forward, so the candidates come in
/// stored order, and within a cell the higher anchor's key sorts first.
#[implement(Service)]
async fn paired(
	&self,
	room_id: &RoomId,
	anchors: Anchors,
	candidates: Vec<TypeStateKey>,
) -> Result<impl Iterator<Item = Pair> + Send + use<>> {
	let Anchors { hi, lo, .. } = anchors;
	let keys = candidates.iter().flat_map(|(kind, state_key)| {
		let kind = kind.to_cow_str();

		[hi, lo].into_iter().dedup().map(move |position| {
			key_buf::<MainKey<'_>>((room_id, &kind, state_key, Position(position)))
		})
	});

	let values: Vec<RunHead> = self
		.db
		.roomcellposition_shorteventid
		.raw_stream_seeks(keys, row_value)
		.try_collect()
		.await?;

	// A tombstone and a missing row both mean the cell is absent.
	let answers = values.into_iter().batching(move |values| {
		let at_hi = values.next()?;
		let at_lo = if lo < hi { values.next()? } else { at_hi };

		Some((at_hi.flatten(), at_lo.flatten()))
	});

	let pairs = candidates
		.into_iter()
		.zip(answers)
		.map(|(cell, (at_hi, at_lo))| (cell, at_hi, at_lo));

	Ok(pairs)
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
