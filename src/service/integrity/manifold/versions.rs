//! Reads every version's meta row and every group's tail row once, and checks
//! their agreement.
//!
//! A row that does not decode keeps its position or group in the table, marked
//! undecodable, so every later check skips it rather than read it as absent.

use std::collections::BTreeMap;

use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::{
	Result, implement,
	utils::{
		BoolExt, TryReadyExt,
		map::{copied, raise},
	},
};

use super::{Finding, GroupFault, Misplacement, checked, undecodable};
use crate::{
	Services,
	integrity::{ScanExt, Summary},
	rooms::manifold::meta::{Key, Kind, Meta, decode_tail},
};

pub(super) const META: &str = "shortstatehash_statemeta";

/// Holds every version's room and kind, each group's highest version, and each
/// continued group's tail, from one walk of the meta map.
///
/// All versions of a room share one room index.
#[derive(Default)]
pub(super) struct Versions {
	/// Maps each position to its version, `None` when its row does not decode.
	entries: BTreeMap<u64, Option<Version>>,

	/// Maps each group to the highest side version naming it.
	highest: BTreeMap<u64, u64>,

	/// Maps each continued group to its tail, `None` when its row does not
	/// decode.
	tails: BTreeMap<u64, Option<u64>>,

	rooms: Rooms,
}

/// Names what a row's position must hold.
///
/// A side row names its group, so the version there must be a side version of
/// that group, not only a side version.
#[derive(Clone, Copy)]
pub(super) enum Expected {
	Chain,
	Side(u64),
}

/// What the meta map holds at a position.
///
/// A check skips a version whose meta row does not decode, as that row was
/// reported once, but reports one with no meta row at all.
pub(super) enum Held<'a> {
	/// No meta row.
	Absent,

	/// A meta row that does not decode.
	Undecodable,

	/// A version of this room.
	Room(&'a RoomId),
}

#[derive(Clone, Copy)]
struct Version {
	room: usize,
	kind: Kind,
}

#[derive(Default)]
struct Rooms {
	names: Vec<OwnedRoomId>,

	/// Holds each room's oldest version, in the order of `names`.
	oldest: Vec<u64>,

	ids: BTreeMap<OwnedRoomId, usize>,
}

type State = (Summary, Versions);

/// Reads every row of the meta map, recording each one that does not decode.
///
/// A row whose key decodes and whose value does not keeps its position or
/// group in the table, marked undecodable, so later checks skip it rather than
/// read it as absent.
pub(super) async fn meta_rows(
	services: &Services,
	summary: Summary,
	limit: usize,
) -> Result<State> {
	services.db[META]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_fold((summary, Versions::default()), |state, (key, value)| {
			Ok(meta_row(state, key, value, limit))
		})
		.await
}

/// Yields every side version that disagrees with its group, every group over
/// no chain version below it, and every tail row of no group.
///
/// A version or tail row that does not decode is skipped, as it was reported
/// once already.
#[implement(Versions)]
pub(super) fn agreement(&self) -> impl Iterator<Item = Finding> + '_ {
	let groups = self
		.entries
		.iter()
		.filter_map(|(&position, version)| self.disagreement(position, (*version)?));

	let tails = self
		.tails
		.iter()
		.filter_map(|(&group, &tail)| self.orphaned(group, tail?));

	groups.chain(tails)
}

/// Reports a row at `position` in `room_id` whose version is missing, of
/// another room, or of another kind than `expected`.
///
/// It reports nothing when the version holds the row, or when the version's
/// row does not decode.
#[implement(Versions)]
pub(super) fn misplaced(
	&self,
	map: &'static str,
	room_id: &RoomId,
	position: u64,
	expected: Expected,
) -> Option<Finding> {
	let fault = self.misplacement(room_id, position, expected)?;

	Some(Finding::Misplaced {
		map,
		room_id: room_id.to_owned(),
		position,
		fault,
	})
}

/// Returns the tail a group reads as: its tail row's, or its own id without
/// one.
///
/// It returns `None` when the tail row does not decode.
#[implement(Versions)]
pub(super) fn tail(&self, group: u64) -> Option<u64> {
	self.tails
		.get(&group)
		.copied()
		.unwrap_or(Some(group))
}

#[implement(Versions)]
pub(super) fn chains(&self) -> impl Iterator<Item = u64> + '_ {
	self.entries
		.iter()
		.filter(|(_, version)| version.is_some_and(|version| version.kind == Kind::Chain))
		.map(|(&position, _)| position)
}

/// Lists the groups any stored side version names, in order, each with its
/// highest version.
///
/// A later version keeps its group in the reconciliation even when the group's
/// first version is missing.
#[implement(Versions)]
#[inline]
pub(super) fn groups(&self) -> impl Iterator<Item = (u64, u64)> + '_ { copied(&self.highest) }

/// Says what the meta map holds at a position: no row, one that does not
/// decode, or a version of a room.
///
/// Callers report a position with no row, and skip one whose row does not
/// decode, which the meta walk reported.
#[implement(Versions)]
pub(super) fn get(&self, position: u64) -> Held<'_> {
	match self.entries.get(&position) {
		| None => Held::Absent,
		| Some(None) => Held::Undecodable,
		| Some(&Some(version)) => Held::Room(self.room(version)),
	}
}

/// Tells whether a position lies below every version of a room, as the states a
/// purge deleted do.
///
/// A room joined again after its purge starts a new chain above them, and one
/// that was not has no version.
#[implement(Versions)]
pub(super) fn predates(&self, position: u64, room_id: &RoomId) -> bool {
	self.rooms
		.ids
		.get(room_id)
		.is_none_or(|&room| position < self.rooms.oldest[room])
}

fn meta_row((summary, versions): State, key: &[u8], value: &[u8], limit: usize) -> State {
	match Key::decode(key) {
		| Err(_) => (summary.record(&undecodable(META, key), limit), versions),
		| Ok(Key::Version(position)) => {
			let meta = Meta::decode(value).ok();
			let summary = checked(summary, meta.is_some(), META, key, limit);

			(summary, versions.entered(position, meta))
		},
		| Ok(Key::Tail(group)) => {
			let tail = decode_tail(value).ok();
			let summary = checked(summary, tail.is_some(), META, key, limit);

			(summary, versions.tailed(group, tail))
		},
	}
}

#[implement(Versions)]
fn entered(mut self, position: u64, meta: Option<Meta<'_>>) -> Self {
	let version = meta.map(|Meta { room_id, kind }| Version {
		room: self.rooms.interned(room_id, position),
		kind,
	});

	if let Some(Version { kind: Kind::Side { group, .. }, .. }) = version {
		raise(&mut self.highest, group, position);
	}

	self.entries.insert(position, version);
	self
}

#[implement(Versions)]
fn tailed(mut self, group: u64, tail: Option<u64>) -> Self {
	self.tails.insert(group, tail);
	self
}

/// Returns a room's index, adding the room at its first version.
///
/// The meta map is walked in order of position, so the first version met of a
/// room is its oldest.
#[implement(Rooms)]
fn interned(&mut self, room_id: &RoomId, position: u64) -> usize {
	self.ids
		.get(room_id)
		.copied()
		.unwrap_or_else(|| self.added(room_id, position))
}

#[implement(Rooms)]
fn added(&mut self, room_id: &RoomId, position: u64) -> usize {
	let index = self.names.len();

	self.names.push(room_id.to_owned());
	self.oldest.push(position);
	self.ids.insert(room_id.to_owned(), index);
	index
}

/// Reports a side version that fails its group.
///
/// A group's first version must overlay a chain version of its room below the
/// group; every later version must name the first's room and anchor, and sit
/// above it.
#[implement(Versions)]
fn disagreement(&self, position: u64, version: Version) -> Option<Finding> {
	let Kind::Side { group, anchor } = version.kind else {
		return None;
	};

	let (agrees, fault) = if position == group {
		let agrees = self.holds(anchor, |other| {
			other.kind == Kind::Chain && other.room == version.room && anchor < group
		})?;

		(agrees, GroupFault::AnchorNotChain)
	} else {
		let agrees = self.holds(group, |first| {
			first.kind == version.kind && first.room == version.room && group < position
		})?;

		(agrees, GroupFault::Disagrees)
	};

	agrees
		.is_false()
		.then_some(Finding::Group { position, group, fault })
}

#[implement(Versions)]
fn orphaned(&self, group: u64, tail: u64) -> Option<Finding> {
	self.holds(group, |version| starts(version, group))?
		.is_false()
		.then_some(Finding::Tail { group, tail, newest: None })
}

/// Tests the version at a position.
///
/// A position with no version fails the test, and one whose row does not
/// decode answers `None`, so its caller skips the check.
#[implement(Versions)]
fn holds<F>(&self, position: u64, test: F) -> Option<bool>
where
	F: FnOnce(Version) -> bool,
{
	self.entries
		.get(&position)
		.map_or(Some(false), |&version| version.map(test))
}

#[implement(Versions)]
fn misplacement(
	&self,
	room_id: &RoomId,
	position: u64,
	expected: Expected,
) -> Option<Misplacement> {
	let Some(version) = self.entries.get(&position) else {
		return Some(Misplacement::NoVersion);
	};

	let version = (*version)?;
	let kind = match (expected, version.kind) {
		| (Expected::Chain, Kind::Chain) => true,
		| (Expected::Side(group), Kind::Side { group: of, .. }) => group == of,
		| _ => false,
	};

	let room = self.room(version) == room_id;

	room.is_false()
		.then_some(Misplacement::OtherRoom)
		.or_else(|| kind.is_false().then_some(Misplacement::OtherKind))
}

#[implement(Versions)]
#[inline]
fn room(&self, version: Version) -> &RoomId { &self.rooms.names[version.room] }

fn starts(version: Version, position: u64) -> bool {
	matches!(version.kind, Kind::Side { group, .. } if group == position)
}
