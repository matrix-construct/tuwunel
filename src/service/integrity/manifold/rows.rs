//! Reads the chain and side rows, each map once, checking where each sits and
//! tallying the side rows by group.
//!
//! What the scans tally is reconciled after the last of them: each group's
//! newest row against its tail.

use std::{collections::BTreeMap, str::from_utf8};

use ruma::RoomId;
use serde::Serialize;
use tuwunel_core::{Result, implement, itertools::Itertools, utils::TryReadyExt};
use tuwunel_database::{SEP, deserialize_key, serialize_key};

use super::{
	Finding, checked, recorded, undecodable,
	versions::{Expected, Versions},
};
use crate::{
	Services,
	integrity::{ScanExt, Summary, leading_record},
	rooms::manifold::key::{MainKey, Position, SideKey, decode_cell},
};

pub(super) const MAIN: &str = "roomcellposition_shorteventid";

pub(super) const SIDE: &str = "roomgroupcellposition_shorteventid";

/// Tallies what the row walks found.
///
/// It holds one entry for each group, never one for each row.
#[derive(Default)]
pub(super) struct Rows {
	/// Maps each group to its highest side row's position.
	groups: BTreeMap<u64, u64>,
}

type State = (Summary, Rows);

/// Checks where each chain row sits, recording each row that does not decode
/// or sits where no chain version of its room is.
pub(super) async fn chain_rows(
	services: &Services,
	versions: &Versions,
	state: State,
	limit: usize,
) -> Result<State> {
	services.db[MAIN]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_fold(state, |state, (key, value)| {
			Ok(chain_row(versions, state, key, value, limit))
		})
		.await
}

/// Raises each group's highest side row, recording each row that does not
/// decode or sits where no version of its room and group is.
///
/// The reconciliation compares each group's highest row with its tail.
pub(super) async fn side_rows(
	services: &Services,
	versions: &Versions,
	state: State,
	limit: usize,
) -> Result<State> {
	services.db[SIDE]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_fold(state, |state, (key, value)| {
			Ok(side_row(versions, state, key, value, limit))
		})
		.await
}

/// Yields every group whose tail is not its newest version.
///
/// The groups checked include those named only by a stored version: a group's
/// rows may be gone while its versions' meta rows still name it.
#[implement(Rows)]
pub(super) fn reconcile<'a>(
	&'a self,
	versions: &'a Versions,
) -> impl Iterator<Item = Finding> + 'a {
	self.groups
		.keys()
		.copied()
		.merge(versions.groups())
		.dedup()
		.filter_map(|group| self.mistailed(versions, group))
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

fn chain_row(
	versions: &Versions,
	(summary, rows): State,
	key: &[u8],
	value: &[u8],
	limit: usize,
) -> State {
	let Some((room_id, _, _, Position(position))) = split_main(key) else {
		return (summary.record(&undecodable(MAIN, key), limit), rows);
	};

	let summary = checked(summary, decode_cell(value).is_ok(), MAIN, key, limit);
	let misplaced = versions.misplaced(MAIN, room_id, position, Expected::Chain);

	(recorded(summary, misplaced, limit), rows)
}

fn split_main(key: &[u8]) -> Option<MainKey<'_>> {
	let (head, position) = positioned(key)?;
	let (room_id, cell) = room(head)?;
	let (kind, state_key) = names(cell?)?;

	exact(key, (room_id, kind, state_key, position))
}

fn side_row(
	versions: &Versions,
	(summary, rows): State,
	key: &[u8],
	value: &[u8],
	limit: usize,
) -> State {
	let Some((room_id, group, _, _, Position(position))) = split_side(key) else {
		return (summary.record(&undecodable(SIDE, key), limit), rows);
	};

	let summary = checked(summary, decode_cell(value).is_ok(), SIDE, key, limit);
	let misplaced = versions.misplaced(SIDE, room_id, position, Expected::Side(group));

	(recorded(summary, misplaced, limit), rows.grouped(group, position))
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
fn grouped(mut self, group: u64, position: u64) -> Self {
	raise(&mut self.groups, group, position);
	self
}

/// Reports a group whose tail is not its newest version by its rows.
///
/// The tail is the group's tail row, or its own id without one; a tail row that
/// does not decode was reported already, and skips the group.
#[implement(Rows)]
fn mistailed(&self, versions: &Versions, group: u64) -> Option<Finding> {
	let newest = self
		.groups
		.get(&group)
		.copied()
		.unwrap_or(group)
		.max(group);

	let tail = versions.tail(group)?;

	tail.ne(&newest)
		.then_some(Finding::Tail { group, tail, newest: Some(newest) })
}

fn raise<K: Ord>(newest: &mut BTreeMap<K, u64>, key: K, position: u64) {
	let newest = newest.entry(key).or_insert(position);

	*newest = position.max(*newest);
}
