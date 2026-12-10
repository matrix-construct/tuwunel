//! Checks the state manifold's stored rows against each other.
//!
//! Each map is walked once, whole, and cross-checked through tables of
//! versions, positions, groups and rooms. The tables grow with the store's
//! versions, about one entry each, never with its rows. The walk compares maps
//! read at different moments, so it runs where nothing else writes.

#[cfg(test)]
mod tests;
mod versions;

use std::fmt;

use futures::FutureExt;
use tuwunel_core::{Result, utils::BoolExt};
use tuwunel_database::KeyBuf;

use self::versions::meta_rows;
use super::{Check, Report, Summary};
use crate::Services;

/// The state manifold's stored versions, checked against each other.
///
/// It needs a database nothing else writes: its scans read the maps at
/// different moments, so a version written between two of them would read as
/// a defect.
pub static CHECK: Check = Check {
	name: "state-versions",
	about: "Every side version agrees with its group, and every group tail row names a group",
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

		/// The group's newest version by its rows; none when no side version
		/// starts the group.
		newest: Option<u64>,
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

/// Walks every map once and counts what it finds, keeping the first `limit`
/// rendered.
///
/// It reads the meta map whole, then checks each group's versions and tail row
/// against each other.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn walk(services: &Services, limit: usize) -> Result<Summary> {
	let (summary, versions) = meta_rows(services, Summary::default(), limit).await?;

	Ok(recorded(summary, versions.agreement(), limit))
}

impl Report for Finding {
	fn kind(&self) -> &'static str {
		match self {
			| Self::Undecodable { .. } => "undecodable-row",
			| Self::Group { fault: GroupFault::Disagrees, .. } => "group-disagrees",
			| Self::Group { fault: GroupFault::AnchorNotChain, .. } => "anchor-not-chain",
			| Self::Tail { newest: None, .. } => "tail-without-group",
			| Self::Tail { newest: Some(_), .. } => "tail-mismatch",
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
		}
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

fn undecodable(map: &'static str, key: &[u8]) -> Finding {
	Finding::Undecodable { map, key: KeyBuf::from_slice(key) }
}
