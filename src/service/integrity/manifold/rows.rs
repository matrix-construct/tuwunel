//! Reads the chain, side and index rows and each room's pointer, each map once,
//! and the version row of each pointed room's current state.
//!
//! It checks the event each state row names, and tallies the rows by position,
//! group and room.
//!
//! What the scans tally is reconciled after the last of them: each position's
//! rows against its index row, each group's newest row and highest version
//! against its tail, and each pointer against its room's newest index row.

use std::{
	collections::{BTreeMap, BTreeSet},
	str::from_utf8,
	sync::Arc,
};

use futures::{Stream, TryFutureExt, TryStreamExt};
use ruma::{OwnedRoomId, RoomId};
use serde::Serialize;
use tuwunel_core::{
	Result, implement,
	itertools::{EitherOrBoth, Itertools},
	result::NotFound,
	utils::{
		IterStream, TryReadyExt,
		map::{copied, raise},
		stream::TryWidebandExt,
		u64_from_bytes,
	},
};
use tuwunel_database::{Interfix, KeyBuf, Map, SEP, deserialize_key, serialize_key};
use tuwunel_matrix::ShortEventId;

use super::{
	Finding, IndexFault, Report,
	events::row_event,
	recorded, tallied, undecodable,
	versions::{Expected, Versions},
};
use crate::{
	Services,
	integrity::{ScanExt, Summary, leading_record},
	rooms::manifold::{
		index::{Changed, Value as IndexValue},
		key::{CurrentVersionKey, IndexKey, MainKey, Position, SideKey, decode_cell},
	},
};

pub(super) const MAIN: &str = "roomcellposition_shorteventid";

pub(super) const SIDE: &str = "roomgroupcellposition_shorteventid";

pub(super) const INDEX: &str = "roomposition_changedcells";

pub(super) const POINTER: &str = "roomid_shortstatehash";

pub(super) const CURRENT: &str = "roomcell_shorteventid";

pub(super) type Pointers = BTreeMap<OwnedRoomId, u64>;

/// Tallies what the row walks found.
///
/// It holds one entry for each chain position, each group and each room, never
/// one for each row.
#[derive(Default)]
pub(super) struct Rows {
	/// Maps each chain position to its index row and count of chain rows.
	chains: BTreeMap<u64, Chain>,

	/// Maps each group to its highest side row's position.
	groups: BTreeMap<u64, u64>,

	/// Maps each room to its newest index row's position.
	newest: BTreeMap<OwnedRoomId, u64>,

	/// Holds each room with a chain, side or index row that does not decode.
	damaged: BTreeSet<OwnedRoomId>,
}

#[derive(Default)]
struct Chain {
	index: Option<Entries>,
	rows: u32,
}

/// Says what an index row tells of its cells: their count, or nothing.
///
/// A sparse row naming no cell counts zero; a dense or undecodable one gives no
/// count, so no number of chain rows exceeds it.
#[derive(Clone, Copy)]
enum Entries {
	Unknown,
	Sparse(u32),
}

/// Carries an index row as its check found it: where it sits, unless its key
/// does not decode, and what it found wrong.
///
/// A row raises its room's newest position wherever it sits, and gives its
/// entries only when it sits at a chain version of its room. Past the run's
/// sample limit its findings are counted by kind, not kept.
struct Indexed {
	located: Option<Located>,
	damaged: Option<OwnedRoomId>,
	findings: Vec<Finding>,
	unrendered: Unrendered,
}

/// What a chain or side row's value names.
#[derive(Clone, Copy)]
enum Named {
	/// A value that does not decode.
	Undecodable,

	/// An empty value, removing the cell.
	Removal,

	/// The short id of the event setting the cell, still to be read.
	Event(ShortEventId),
}

/// Carries a split chain or side row to its value's checks.
///
/// Its map, room and position name the row in what the checks find.
struct StateRow<'a> {
	map: &'static str,
	key: &'a [u8],
	room_id: &'a RoomId,
	cell: Cell<'a>,
	position: u64,
	value: Named,
}

/// Carries a chain or side row as its checks found it: what it adds to the
/// tallies, the room it marks damaged, and what it found wrong.
///
/// A row's value is reported before its placement.
struct Read {
	tally: Option<Tally>,
	damaged: Option<OwnedRoomId>,
	findings: Vec<Finding>,
}

/// What a chain or side row adds to the tallies.
#[derive(Clone, Copy)]
enum Tally {
	/// A chain row at a chain version of its room, counted at its position.
	Counted(u64),

	/// A side row of a group, raising the group's newest position.
	Grouped(u64, u64),
}

// An index row's room, position, and entries when its version holds it.
type Located = (OwnedRoomId, u64, Option<Entries>);

// The findings past a row's first `limit`: their kind and count.
type Unrendered = Option<(&'static str, u64)>;

type State = (Summary, Rows);

// A cell as its type and state key.
type Cell<'a> = (&'a str, &'a str);

// The cells a sparse index row names, each once.
type Distinct<'a> = Vec<Cell<'a>>;

/// Reads every room's pointer, recording each row that does not decode.
///
/// Only a pointer whose room id and position both decode enters the map the
/// reconciliation compares.
pub(super) async fn pointers(
	services: &Services,
	summary: Summary,
	limit: usize,
) -> Result<(Summary, Pointers)> {
	services.db[POINTER]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_fold((summary, Pointers::new()), |state, (key, value)| {
			Ok(pointer_row(state, key, value, limit))
		})
		.await
}

/// Checks that the current state of each room with a pointer names the pointer's
/// version.
///
/// It goes by the pointers, so a room whose pointer the migration could not place
/// is reported too: it has no current state. Only the version row is read, never
/// the cells. Rows are read concurrently and recorded in the rooms' order.
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn current_versions(
	services: &Services,
	pointers: &Pointers,
	summary: Summary,
	limit: usize,
) -> Result<Summary> {
	let current = &services.db[CURRENT];

	pointers
		.iter()
		.try_stream()
		.scanned(&services.server)
		.wide_and_then(async |(room_id, &pointer)| {
			current_version(current, room_id, pointer).await
		})
		.ready_try_fold(summary, |summary, finding| Ok(recorded(summary, finding, limit)))
		.await
}

/// Reads every index row, getting the chain row of each cell a sparse one
/// names.
///
/// Every row whose key decodes raises its room's newest position. Only a sparse
/// value gives a count of cells to compare the chain rows with; a dense or
/// undecodable one gives none. Rows are checked concurrently and recorded in
/// their stored order, so a run's samples do not depend on read timing.
pub(super) async fn index_rows(
	services: &Services,
	versions: &Versions,
	summary: Summary,
	limit: usize,
) -> Result<State> {
	let main = &services.db[MAIN];

	services.db[INDEX]
		.raw_scan()
		.scanned(&services.server)
		.map_ok(|(key, value)| (KeyBuf::from_slice(key), IndexValue::from_slice(value)))
		.wide_and_then(async |(key, value)| index_row(main, versions, &key, &value, limit).await)
		.ready_try_fold(
			(summary, Rows::default()),
			|(summary, rows), Indexed { located, damaged, findings, unrendered }| {
				let rows = located.into_iter().fold(rows, Rows::located);
				let rows = damaged.into_iter().fold(rows, Rows::damage);
				let summary = recorded(summary, findings, limit);
				let summary = unrendered
					.into_iter()
					.fold(summary, |summary, (kind, count)| tallied(summary, kind, count));

				Ok((summary, rows))
			},
		)
		.await
}

/// Counts the chain rows at each position, recording each row that does not
/// decode, sits where no chain version of its room is, or names an event not
/// of its cell.
///
/// The reconciliation compares each position's count with the distinct cells
/// its sparse index row names. Each walk leaves a row out of its position's
/// count when the version there is missing, of another room or of another
/// kind, so a fault in another room never skews a version's count. A missing
/// event is reported only in a room with a pointer. Rows are checked
/// concurrently and recorded in their stored order.
pub(super) async fn chain_rows(
	services: &Services,
	versions: &Versions,
	pointers: &Pointers,
	state: State,
	limit: usize,
) -> Result<State> {
	services.db[MAIN]
		.raw_scan()
		.scanned(&services.server)
		.map_ok(owned)
		.wide_and_then(async |(key, value)| {
			chain_row(services, versions, pointers, &key, value).await
		})
		.ready_try_fold(state, |state, read| Ok(folded(state, read, limit)))
		.await
}

/// Raises each group's highest side row, recording each row that does not
/// decode, sits where no version of its room and group is, or names an event
/// not of its cell.
///
/// The reconciliation compares each group's highest row with its tail. A
/// missing event is reported only in a room with a pointer. Rows are checked
/// concurrently and recorded in their stored order.
pub(super) async fn side_rows(
	services: &Services,
	versions: &Versions,
	pointers: &Pointers,
	state: State,
	limit: usize,
) -> Result<State> {
	services.db[SIDE]
		.raw_scan()
		.scanned(&services.server)
		.map_ok(owned)
		.wide_and_then(async |(key, value)| {
			side_row(services, versions, pointers, &key, value).await
		})
		.ready_try_fold(state, |state, read| Ok(folded(state, read, limit)))
		.await
}

/// Yields every chain position with more rows than its index row names, every
/// chain version with no index row, every group whose tail is not its newest
/// version, and every pointer that is not its room's newest index row.
///
/// The groups checked include those named only by a stored version: a group's
/// rows may be gone while its versions' meta rows still name it.
#[implement(Rows)]
pub(super) fn reconcile<'a>(
	&'a self,
	versions: &'a Versions,
	pointers: &'a Pointers,
) -> impl Iterator<Item = Finding> + 'a {
	let beyond = self
		.chains
		.iter()
		.filter_map(|(&position, chain)| chain.beyond(position));

	let unindexed = versions
		.chains()
		.filter(|position| {
			self.chains
				.get(position)
				.is_none_or(|chain| chain.index.is_none())
		})
		.map(|position| Finding::Index { position, fault: IndexFault::Missing });

	let tails = copied(&self.groups)
		.merge_join_by(versions.groups(), |(group, _), (other, _)| group.cmp(other))
		.filter_map(|newest| mistailed(versions, newest));

	let pointers = pointers
		.iter()
		.filter_map(|(room_id, &pointer)| self.mispointed(room_id, pointer));

	beyond
		.chain(unindexed)
		.chain(tails)
		.chain(pointers)
}

/// Whether a room holds a chain, side or index row that does not decode.
///
/// The manifold's reads of such a room may meet that row, so a check reading
/// through them skips the room.
#[implement(Rows)]
#[inline]
pub(super) fn damaged(&self, room_id: &RoomId) -> bool { self.damaged.contains(room_id) }

fn pointer_row(
	(summary, pointers): (Summary, Pointers),
	key: &[u8],
	value: &[u8],
	limit: usize,
) -> (Summary, Pointers) {
	let room_id: Option<&RoomId> = from_utf8(key)
		.ok()
		.and_then(|room_id| room_id.try_into().ok());

	match room_id.zip(u64_from_bytes(value).ok()) {
		| Some((room_id, pointer)) => (summary, pointed(pointers, room_id, pointer)),
		| None => (summary.record(&undecodable(POINTER, key), limit), pointers),
	}
}

fn pointed(mut pointers: Pointers, room_id: &RoomId, pointer: u64) -> Pointers {
	pointers.insert(room_id.to_owned(), pointer);
	pointers
}

#[tracing::instrument(level = "debug", skip_all)]
async fn current_version(
	current: &Arc<Map>,
	room_id: &RoomId,
	pointer: u64,
) -> Result<Option<Finding>> {
	let key: CurrentVersionKey<'_> = (room_id, Interfix);
	let key = serialize_key(key)?;
	let version = current.get(&key).await.present()?;
	let version = version.as_deref().map(u64_from_bytes);
	let differs = |version| Finding::Current {
		room_id: room_id.to_owned(),
		pointer,
		version,
	};

	Ok(match version {
		| None => Some(differs(None)),
		| Some(Ok(version)) => version
			.ne(&pointer)
			.then(|| differs(Some(version))),
		| Some(Err(_)) => Some(undecodable(CURRENT, &key)),
	})
}

async fn index_row(
	main: &Arc<Map>,
	versions: &Versions,
	key: &[u8],
	value: &[u8],
	limit: usize,
) -> Result<Indexed> {
	let Some((room_id, Position(position))) = split_index(key) else {
		let findings = vec![undecodable(INDEX, key)];

		return Ok(Indexed {
			located: None,
			damaged: damaged_room(key),
			findings,
			unrendered: None,
		});
	};

	let misplaced = versions.misplaced(INDEX, room_id, position, Expected::Chain);
	let (entries, cells, malformed) = match distinct(value) {
		| Ok(None) => (Entries::Unknown, Distinct::new(), None),
		| Err(_) => (Entries::Unknown, Distinct::new(), Some(undecodable(INDEX, key))),
		| Ok(Some(cells)) => (Entries::Sparse(count(cells.len())), cells, None),
	};

	let entries = misplaced.is_none().then_some(entries);
	let damaged = malformed.is_some().then(|| room_id.to_owned());
	let found = misplaced.into_iter().chain(malformed).collect();
	let (findings, unrendered) = missing(main, room_id, position, &cells)
		.ready_try_fold((found, None), |kept, finding| Ok(retained(kept, finding, limit)))
		.await?;

	let located = Some((room_id.to_owned(), position, entries));

	Ok(Indexed { located, damaged, findings, unrendered })
}

// Keeps a row's first `limit` findings and counts the rest, which a run would
// not render.
fn retained(
	(mut findings, unrendered): (Vec<Finding>, Unrendered),
	finding: Finding,
	limit: usize,
) -> (Vec<Finding>, Unrendered) {
	if findings.len() < limit {
		findings.push(finding);
		return (findings, unrendered);
	}

	let (kind, count) = unrendered.unwrap_or_else(|| (finding.kind(), 0));

	(findings, Some((kind, count.saturating_add(1))))
}

/// Splits an index key by hand into its room and position.
///
/// The codec's decoder asserts on a damaged key in a debug build, so a check
/// splits each key's records itself and hands the codec only the position's
/// eight bytes. A key that does not split as its map stores it does not decode.
/// Re-encoding the fields must reproduce the key byte for byte, so a change in
/// the codec's layout is detected.
fn split_index(key: &[u8]) -> Option<IndexKey<'_>> {
	let (head, position) = positioned(key)?;
	let (room_id, None) = room(head)? else {
		return None;
	};

	exact(key, (room_id, position))
}

fn positioned(key: &[u8]) -> Option<(&[u8], Position)> {
	let (head, position) = key.split_last_chunk::<8>()?;
	let head = head.strip_suffix(&[SEP])?;
	let position = deserialize_key(position.as_slice()).ok()?;

	Some((head, position))
}

fn room(bytes: &[u8]) -> Option<(&RoomId, Option<&[u8]>)> {
	let (room_id, rest) = leading_record(bytes);
	let room_id = from_utf8(room_id).ok()?.try_into().ok()?;

	Some((room_id, rest))
}

fn exact<K: Serialize>(key: &[u8], decoded: K) -> Option<K> {
	serialize_key(&decoded)
		.is_ok_and(|encoded| encoded.as_slice().eq(key))
		.then_some(decoded)
}

/// Returns the distinct cells a sparse index row names, in any order, or `None`
/// for a dense row.
///
/// A reader takes entries in any count and order, so a repeated one names its
/// cell once.
fn distinct(value: &[u8]) -> Result<Option<Distinct<'_>>> {
	match Changed::decode(value)? {
		| Changed::Dense => Ok(None),
		| Changed::Sparse(cells) => cells
			.collect::<Result<_>>()
			.map(deduplicated)
			.map(Some),
	}
}

fn deduplicated(mut cells: Distinct<'_>) -> Distinct<'_> {
	cells.sort_unstable();
	cells.dedup();
	cells
}

fn missing<'a>(
	main: &'a Arc<Map>,
	room_id: &'a RoomId,
	position: u64,
	cells: &'a [Cell<'a>],
) -> impl Stream<Item = Result<Finding>> + Send + 'a {
	cells
		.iter()
		.copied()
		.try_stream()
		.try_filter_map(move |cell| without_row(main, room_id, position, cell))
}

async fn without_row(
	main: &Arc<Map>,
	room_id: &RoomId,
	position: u64,
	(kind, state_key): Cell<'_>,
) -> Result<Option<Finding>> {
	let key: MainKey<'_> = (room_id, kind, state_key, Position(position));
	let key = serialize_key(key)?;
	let found = main.exists(&key).await.present()?;
	let finding = found.is_none().then(|| Finding::EntryWithoutRow {
		room_id: room_id.to_owned(),
		position,
		cell: (kind.into(), state_key.into()),
	});

	Ok(finding)
}

fn owned((key, value): (&[u8], &[u8])) -> (KeyBuf, Named) {
	let value = match decode_cell(value) {
		| Err(_) => Named::Undecodable,
		| Ok(None) => Named::Removal,
		| Ok(Some(shorteventid)) => Named::Event(shorteventid),
	};

	(KeyBuf::from_slice(key), value)
}

async fn chain_row(
	services: &Services,
	versions: &Versions,
	pointers: &Pointers,
	key: &[u8],
	value: Named,
) -> Result<Read> {
	let Some((room_id, kind, state_key, Position(position))) = split_main(key) else {
		return Ok(unsplit(MAIN, key));
	};

	let row = StateRow {
		map: MAIN,
		key,
		room_id,
		cell: (kind, state_key),
		position,
		value,
	};

	let value_finding = row.valued(services, pointers).await?;
	let misplaced = versions.misplaced(MAIN, room_id, position, Expected::Chain);
	let tally = misplaced
		.is_none()
		.then_some(Tally::Counted(position));

	Ok(row.read(tally, value_finding, misplaced))
}

fn split_main(key: &[u8]) -> Option<MainKey<'_>> {
	let (head, position) = positioned(key)?;
	let (room_id, cell) = room(head)?;
	let (kind, state_key) = names(cell?)?;

	exact(key, (room_id, kind, state_key, position))
}

/// Records a row whose key does not split, marking damaged the room its key
/// leads with, if any.
///
/// A key whose leading record is a room id lies among that room's keys, which
/// the manifold's reads of the room may meet.
fn unsplit(map: &'static str, key: &[u8]) -> Read {
	Read {
		tally: None,
		damaged: damaged_room(key),
		findings: vec![undecodable(map, key)],
	}
}

// The manifold's reads of a room stay within the keys leading with its id and a
// separator, so a key with no separator after its room lies outside them.
fn damaged_room(key: &[u8]) -> Option<OwnedRoomId> {
	room(key)
		.filter(|(_, rest)| rest.is_some())
		.map(|(room_id, _)| room_id.to_owned())
}

/// Checks a state row's value: that it decodes, and that the event it names,
/// if any, is of the row's cell and room.
///
/// A missing event is a finding only in a room with a pointer.
#[implement(StateRow, params = "<'_>")]
async fn valued(&self, services: &Services, pointers: &Pointers) -> Result<Option<Finding>> {
	let Self { map, key, room_id, cell, position, value } = *self;
	let shorteventid = match value {
		| Named::Removal => return Ok(None),
		| Named::Undecodable => return Ok(Some(undecodable(map, key))),
		| Named::Event(shorteventid) => shorteventid,
	};

	let event = |fault| Finding::Event {
		map,
		room_id: room_id.to_owned(),
		position,
		shorteventid,
		fault,
	};

	row_event(services, room_id, cell, shorteventid, pointers.contains_key(room_id))
		.map_ok(|fault| fault.map(event))
		.await
}

/// Gathers what a split state row adds to the tallies and what it found wrong.
///
/// A value that does not decode marks the row's room damaged.
#[implement(StateRow, params = "<'_>")]
fn read(&self, tally: Option<Tally>, value: Option<Finding>, misplaced: Option<Finding>) -> Read {
	Read {
		tally,
		damaged: matches!(self.value, Named::Undecodable).then(|| self.room_id.to_owned()),
		findings: value.into_iter().chain(misplaced).collect(),
	}
}

fn folded(
	(summary, rows): State,
	Read { tally, damaged, findings }: Read,
	limit: usize,
) -> State {
	let rows = match tally {
		| None => rows,
		| Some(Tally::Counted(position)) => rows.counted(position),
		| Some(Tally::Grouped(group, position)) => rows.grouped(group, position),
	};

	let rows = damaged.into_iter().fold(rows, Rows::damage);

	(recorded(summary, findings, limit), rows)
}

async fn side_row(
	services: &Services,
	versions: &Versions,
	pointers: &Pointers,
	key: &[u8],
	value: Named,
) -> Result<Read> {
	let Some((room_id, group, kind, state_key, Position(position))) = split_side(key) else {
		return Ok(unsplit(SIDE, key));
	};

	let row = StateRow {
		map: SIDE,
		key,
		room_id,
		cell: (kind, state_key),
		position,
		value,
	};

	let value_finding = row.valued(services, pointers).await?;
	let misplaced = versions.misplaced(SIDE, room_id, position, Expected::Side(group));
	let tally = Some(Tally::Grouped(group, position));

	Ok(row.read(tally, value_finding, misplaced))
}

fn split_side(key: &[u8]) -> Option<SideKey<'_>> {
	let (head, position) = positioned(key)?;
	let (room_id, rest) = room(head)?;
	let (group, rest) = rest?.split_first_chunk::<8>()?;
	let (kind, state_key) = names(rest.strip_prefix(&[SEP])?)?;

	exact(key, (room_id, u64::from_be_bytes(*group), kind, state_key, position))
}

// A separator inside a state key makes it invalid UTF-8.
fn names(bytes: &[u8]) -> Option<(&str, &str)> {
	let (kind, state_key) = leading_record(bytes);

	Some((from_utf8(kind).ok()?, from_utf8(state_key?).ok()?))
}

#[implement(Rows)]
fn located(self, (room_id, position, entries): Located) -> Self {
	let rows = self.raised(room_id, position);

	entries
		.into_iter()
		.fold(rows, |rows, entries| rows.indexed(position, entries))
}

#[implement(Rows)]
fn damage(mut self, room_id: OwnedRoomId) -> Self {
	self.damaged.insert(room_id);
	self
}

#[implement(Rows)]
fn raised(mut self, room_id: OwnedRoomId, position: u64) -> Self {
	raise(&mut self.newest, room_id, position);
	self
}

#[implement(Rows)]
fn indexed(mut self, position: u64, entries: Entries) -> Self {
	self.chains.entry(position).or_default().index = Some(entries);
	self
}

#[implement(Rows)]
fn counted(mut self, position: u64) -> Self {
	let chain = self.chains.entry(position).or_default();

	chain.rows = chain.rows.saturating_add(1);
	self
}

#[implement(Rows)]
fn grouped(mut self, group: u64, position: u64) -> Self {
	raise(&mut self.groups, group, position);
	self
}

/// Reports a group whose tail lies below its highest version, or is not its
/// newest version by its rows.
///
/// It takes the group with its highest side row, its highest version, or both.
/// The tail is the group's tail row, or its own id without one; a tail row that
/// does not decode was reported already, and skips the group. The two tests
/// stay apart: a version above the tail may have no rows, and a tail whose rows
/// are gone is still the highest version.
fn mistailed(versions: &Versions, newest: EitherOrBoth<(u64, u64)>) -> Option<Finding> {
	let (row, version) = newest.left_and_right();
	let (group, _) = row.or(version)?;
	let tail = versions.tail(group)?;
	let newest_row = row.map_or(group, |(_, row)| row.max(group));

	version
		.map(|(_, highest)| highest)
		.filter(|highest| highest.gt(&tail))
		.or_else(|| tail.ne(&newest_row).then_some(newest_row))
		.map(|newest| Finding::Tail { group, tail, newest: Some(newest) })
}

#[implement(Rows)]
fn mispointed(&self, room_id: &RoomId, pointer: u64) -> Option<Finding> {
	let newest = self.newest.get(room_id).copied();

	newest
		.ne(&Some(pointer))
		.then(|| Finding::Pointer {
			room_id: room_id.to_owned(),
			pointer,
			newest,
		})
}

/// Reports more chain rows at a position than its index row names.
///
/// A position with no index row names none, and a dense or undecodable one
/// names any number.
#[implement(Chain)]
fn beyond(&self, position: u64) -> Option<Finding> {
	let entries = match self.index {
		| Some(Entries::Unknown) => return None,
		| Some(Entries::Sparse(entries)) => Some(entries),
		| None => None,
	};

	self.rows
		.gt(&entries.unwrap_or(0))
		.then_some(Finding::Index {
			position,
			fault: IndexFault::RowsBeyond { rows: self.rows, entries },
		})
}

fn count(cells: usize) -> u32 { u32::try_from(cells).unwrap_or(u32::MAX) }
