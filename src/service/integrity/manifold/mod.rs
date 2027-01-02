//! Checks the state manifold's stored rows against each other and against the
//! events they name.
//!
//! Each map of the versions is walked once, whole, and cross-checked through
//! tables of versions, positions, groups and rooms. Of a room's current state only
//! the version row is read, once for each pointer. The tables grow with the store's
//! versions, about one entry each, never with its rows. The walk compares maps
//! read at different moments, so it runs where nothing else writes.

mod events;
mod rows;
#[cfg(test)]
mod tests;
mod versions;

use std::fmt;

use futures::FutureExt;
use ruma::OwnedRoomId;
use tuwunel_core::{Result, utils::BoolExt};
use tuwunel_database::KeyBuf;
use tuwunel_matrix::TypeStateKey;

use self::{
	events::records,
	rows::{chain_rows, current_versions, index_rows, pointers, side_rows},
	versions::meta_rows,
};
use super::{Check, Report, Summary};
use crate::Services;

/// The state manifold's stored versions, checked against each other.
///
/// It needs a database nothing else writes: its scans read the maps at
/// different moments, so a version written between two of them would read as
/// a defect.
pub(super) static CHECK: Check = Check {
	name: "state-versions",
	about: "Every state version's rows, index, meta and group tail agree; each room's pointer \
	        names its newest chain version, and its current state's version row names its \
	        pointer; each version's row names an event of its own cell and room, stored if the \
	        room has a pointer; and each stored event's recorded after-state holds it in its \
	        cell and differs from the state before it in no other cell, where those rows decode",
	quiescent: true,
	walk: |services, limit| walk(services, limit).boxed(), // type-erasure boundary
};

/// A defect in the stored state versions.
///
/// A run counts each under its kind. A meta row that does not decode is
/// reported once, and every check that would read it skips; a row whose key
/// does not decode is reported once and read by no check.
pub enum Finding {
	/// A row's key or value does not decode as its map stores it.
	Undecodable {
		/// The map holding the row.
		map: &'static str,

		/// The row's key.
		key: KeyBuf,
	},

	/// A side version disagrees with its group's first version, or its group
	/// overlays no chain version of its room below it.
	Group {
		/// The side version's position.
		position: u64,

		/// The group it names.
		group: u64,

		/// How it fails the group.
		fault: GroupFault,
	},

	/// A group's tail row names no group, or not the group's newest version.
	Tail {
		/// The group's id.
		group: u64,

		/// The tail the group reads as: its tail row's, or its own id without one.
		tail: u64,

		/// The group's newest version; none when no side version starts the
		/// group.
		///
		/// It is the highest by the meta rows when that lies above the tail,
		/// else the highest by the side rows, or the group's own id when it has
		/// no side row.
		newest: Option<u64>,
	},

	/// An index row names a cell with no chain row at its position.
	EntryWithoutRow {
		/// The room its key names.
		room_id: OwnedRoomId,

		/// The position its key names.
		position: u64,

		/// The cell it names.
		cell: TypeStateKey,
	},

	/// A chain version's index row and its chain rows disagree.
	Index {
		/// The chain version's position.
		position: u64,

		/// How they disagree.
		fault: IndexFault,
	},

	/// A row sits at a position naming no version of its room, or one of
	/// another kind.
	Misplaced {
		/// The map holding the row.
		map: &'static str,

		/// The room its key names.
		room_id: OwnedRoomId,

		/// The position its key names.
		position: u64,

		/// How the version there fails it.
		fault: Misplacement,
	},

	/// A room's pointer is not its newest chain version.
	Pointer {
		/// The room.
		room_id: OwnedRoomId,

		/// The position the pointer names.
		pointer: u64,

		/// The room's newest index row; none when it has none.
		newest: Option<u64>,
	},

	/// A room's current state names another version than its pointer, or none.
	Current {
		/// The room.
		room_id: OwnedRoomId,

		/// The position the pointer names.
		pointer: u64,

		/// The version the current state names; none when it has no version row.
		version: Option<u64>,
	},

	/// An event's after-state record does not hold the event's change alone.
	Record {
		/// The event's short id.
		shorteventid: u64,

		/// How the record disagrees with the event.
		fault: RecordFault,
	},

	/// A row's event is of another cell or room, is not stored, or does not
	/// read.
	Event {
		/// The map holding the row.
		map: &'static str,

		/// The room its key names.
		room_id: OwnedRoomId,

		/// The position its key names.
		position: u64,

		/// The event's short id, the row's value.
		shorteventid: u64,

		/// How the event fails the row.
		fault: EventFault,
	},
}

/// How a side version fails its group.
///
/// Every later version of a group is checked against the group's first, and
/// the first against its anchor.
#[derive(Clone, Copy)]
pub enum GroupFault {
	/// Its room or anchor differs from its group's first version, or it sits
	/// below the group.
	Disagrees,

	/// The group's anchor is not a chain version of its room below the group.
	AnchorNotChain,
}

/// How a chain version's index row and its chain rows disagree.
///
/// If chain rows survive a missing index row, `Missing` reports the absent
/// index row and `RowsBeyond` the surviving rows.
#[derive(Clone, Copy)]
pub enum IndexFault {
	/// More chain rows sit at the position than its index row names, or it has
	/// no index row.
	RowsBeyond {
		/// The chain rows at the position.
		rows: u32,

		/// The distinct cells its index row names; none without an index row.
		entries: Option<u32>,
	},

	/// A chain version has no index row.
	Missing,
}

/// How the version at a row's position fails the row.
///
/// When a version's meta row does not decode, the walk reports that meta row
/// once and skips the placement checks of the rows at its position.
#[derive(Clone, Copy)]
pub enum Misplacement {
	/// No version is there.
	NoVersion,

	/// The version there is of another room.
	OtherRoom,

	/// The version there is of another kind: a chain version under a side row,
	/// a side version under a chain row, or a version of another group.
	OtherKind,
}

/// How an event's after-state record disagrees with the event.
///
/// The check skips a record whose event is not stored. It also skips one whose
/// two states are absent and older than every version of the event's room, as a
/// purge leaves them.
#[derive(Clone, Copy)]
pub enum RecordFault {
	/// A state it records has no version.
	Unresolved,

	/// Its versions are of another room, its after-state does not hold the
	/// event, or another cell differs between them.
	Mismatch,
}

/// How a row's event fails the row.
///
/// A missing event is reported only in a room with a pointer, as a room
/// without one may name events a purge removed.
#[derive(Clone, Copy)]
pub enum EventFault {
	/// The event is of another cell or room.
	Misfiled,

	/// The event is not stored.
	Missing,

	/// The event's id or stored copy does not decode.
	Unreadable,

	/// The event's timeline mapping does not decode.
	MalformedMapping,
}

/// Walks each map of the versions once, reads the version row of each pointed
/// room's current state, and counts what it finds, keeping the first `limit`
/// rendered.
///
/// Reading the meta map first lets the later scans check each row's position
/// for its version's room, kind and group.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn walk(services: &Services, limit: usize) -> Result<Summary> {
	let (summary, versions) = meta_rows(services, Summary::default(), limit).await?;
	let summary = recorded(summary, versions.agreement(), limit);
	let (summary, pointers) = pointers(services, summary, limit).await?;
	let summary = current_versions(services, &pointers, summary, limit).await?;
	let state = index_rows(services, &versions, summary, limit).await?;
	let state = chain_rows(services, &versions, &pointers, state, limit).await?;
	let (summary, rows) = side_rows(services, &versions, &pointers, state, limit).await?;
	let summary = records(services, &versions, &rows, summary, limit).await?;

	Ok(recorded(summary, rows.reconcile(&versions, &pointers), limit))
}

impl Report for Finding {
	fn kind(&self) -> &'static str {
		match self {
			| Self::Undecodable { .. } => "undecodable-row",
			| Self::Group { fault: GroupFault::Disagrees, .. } => "group-disagrees",
			| Self::Group { fault: GroupFault::AnchorNotChain, .. } => "anchor-not-chain",
			| Self::Tail { newest: None, .. } => "tail-without-group",
			| Self::Tail { newest: Some(_), .. } => "tail-mismatch",
			| Self::EntryWithoutRow { .. } => "index-entry-without-row",
			| Self::Index { fault: IndexFault::RowsBeyond { .. }, .. } => "rows-without-index",
			| Self::Index { fault: IndexFault::Missing, .. } => "version-without-index",
			| Self::Misplaced { fault: Misplacement::NoVersion, .. } => "row-without-version",
			| Self::Misplaced { fault: Misplacement::OtherRoom, .. } => "row-in-other-room",
			| Self::Misplaced { fault: Misplacement::OtherKind, .. } => "row-of-other-kind",
			| Self::Pointer { .. } => "pointer-not-newest",
			| Self::Current { .. } => "current-not-pointer",
			| Self::Record { fault: RecordFault::Unresolved, .. } => "record-unresolved",
			| Self::Record { fault: RecordFault::Mismatch, .. } => "record-mismatch",
			| Self::Event { fault: EventFault::Misfiled, .. } => "misfiled-event",
			| Self::Event { fault: EventFault::Missing, .. } => "missing-event",
			| Self::Event { fault: EventFault::Unreadable, .. } => "unreadable-event",
			| Self::Event { fault: EventFault::MalformedMapping, .. } => "malformed-mapping",
		}
	}
}

impl fmt::Display for Finding {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			| Self::Undecodable { map, key } => {
				write!(f, "{map} row does not decode: {}", key.escape_ascii())
			},
			| Self::Group {
				position,
				group,
				fault: GroupFault::Disagrees,
			} => {
				write!(
					f,
					"side version {position} disagrees with the first version of group {group}"
				)
			},
			| Self::Group {
				position,
				group,
				fault: GroupFault::AnchorNotChain,
			} => {
				write!(
					f,
					"group {group} at {position} overlays no chain version of its room below it"
				)
			},
			| Self::Tail { group, tail, newest: None } => {
				write!(
					f,
					"tail row of {group} names {tail}, but no side version starts that group"
				)
			},
			| Self::Tail { group, tail, newest: Some(newest) } => {
				write!(
					f,
					"group {group} reads its tail as {tail}, not its newest version {newest}"
				)
			},
			| Self::EntryWithoutRow {
				room_id,
				position,
				cell: (kind, state_key),
			} => {
				write!(
					f,
					"index row of {position} in {room_id} names ({kind}, {state_key:?}), which \
					 has no chain row there"
				)
			},
			| Self::Index {
				position,
				fault: IndexFault::RowsBeyond { rows, entries: Some(entries) },
			} => {
				write!(f, "{rows} chain rows sit at {position}, whose index row names {entries}")
			},
			| Self::Index {
				position,
				fault: IndexFault::RowsBeyond { rows, entries: None },
			} => {
				write!(f, "{rows} chain rows sit at {position}, which has no index row")
			},
			| Self::Index { position, fault: IndexFault::Missing } => {
				write!(f, "chain version {position} has no index row")
			},
			| Self::Misplaced { map, room_id, position, fault } => {
				write!(f, "{map} row at {position} in {room_id} names {fault}")
			},
			| Self::Pointer { room_id, pointer, newest: Some(newest) } => {
				write!(
					f,
					"pointer of {room_id} names {pointer}, not its newest chain version {newest}"
				)
			},
			| Self::Pointer { room_id, pointer, newest: None } => {
				write!(
					f,
					"pointer of {room_id} names {pointer}, but the room has no chain version"
				)
			},
			| Self::Current { room_id, pointer, version: Some(version) } => {
				write!(
					f,
					"current state of {room_id} names {version}, not the room's pointer \
					 {pointer}"
				)
			},
			| Self::Current { room_id, pointer, version: None } => {
				write!(
					f,
					"current state of {room_id} names no version, but the room's pointer names \
					 {pointer}"
				)
			},
			| Self::Record {
				shorteventid,
				fault: RecordFault::Unresolved,
			} => {
				write!(
					f,
					"after-state record of event {shorteventid} names a state with no version"
				)
			},
			| Self::Record {
				shorteventid,
				fault: RecordFault::Mismatch,
			} => {
				write!(
					f,
					"after-state record of event {shorteventid} does not hold the event's \
					 change alone"
				)
			},
			| Self::Event {
				map,
				room_id,
				position,
				shorteventid,
				fault,
			} => {
				write!(
					f,
					"{map} row at {position} in {room_id} names event {shorteventid}, {fault}"
				)
			},
		}
	}
}

impl fmt::Display for EventFault {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			| Self::Misfiled => "of another cell or room",
			| Self::Missing => "which is not stored",
			| Self::Unreadable => "which does not read",
			| Self::MalformedMapping => "whose timeline mapping does not decode",
		})
	}
}

impl fmt::Display for Misplacement {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			| Self::NoVersion => "no version",
			| Self::OtherRoom => "a version of another room",
			| Self::OtherKind => "a version of another kind",
		})
	}
}

fn checked(
	summary: Summary,
	decoded: bool,
	map: &'static str,
	key: &[u8],
	limit: usize,
) -> Summary {
	recorded(summary, decoded.is_false().then(|| undecodable(map, key)), limit)
}

fn recorded<Findings>(summary: Summary, findings: Findings, limit: usize) -> Summary
where
	Findings: IntoIterator<Item = Finding>,
{
	findings
		.into_iter()
		.fold(summary, |summary, finding| summary.record(&finding, limit))
}

fn tallied(mut summary: Summary, kind: &'static str, count: u64) -> Summary {
	let total = summary.counts.entry(kind).or_default();

	*total = total.saturating_add(count);
	summary
}

fn undecodable(map: &'static str, key: &[u8]) -> Finding {
	Finding::Undecodable { map, key: KeyBuf::from_slice(key) }
}
