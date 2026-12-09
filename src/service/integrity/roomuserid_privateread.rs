//! Private read markers in `roomuserid_privateread`.
//!
//! A marker's value leads with the position it names, as eight big-endian bytes.
//! This server assigns positions below 2^63, so one at or above it is a
//! backfilled count stored by its bits: it names no event and outranks every
//! position assigned here.

use std::fmt;

use futures::Stream;
use tuwunel_core::{Result, utils::TryReadyExt};
use tuwunel_database::KeyBuf;
use tuwunel_matrix::PduCount;

use super::{Check, Report, ScanExt, tally};
use crate::Services;

pub(super) static CHECK: Check = Check {
	name: "private-reads",
	about: "No private read marker holds a backfilled position",
	quiescent: false,
	walk: |services, limit| tally(scan(services), limit),
};

/// A private read marker no reader can use.
///
/// Each finding carries the stored key, which names the marker's room, user and
/// thread, so a report shows the row and a repair can remove it.
pub enum Finding {
	/// The marker's position has its high bit set, as a backfilled count's bits
	/// do.
	Backfilled {
		/// The stored key.
		key: KeyBuf,

		/// The stored position.
		position: u64,
	},

	/// The value is too short to hold a position.
	Unparsable {
		/// The stored key.
		key: KeyBuf,
	},
}

/// Streams each marker at a backfilled position and each value too short to
/// read.
///
/// Keys are taken as opaque bytes, so unthreaded and per-thread markers are
/// covered alike.
#[tracing::instrument(level = "trace", skip_all)]
pub fn scan(services: &Services) -> impl Stream<Item = Result<Finding>> + Send + '_ {
	services.db["roomuserid_privateread"]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_filter_map(|(key, value)| Ok(classify(key, value)))
}

impl Report for Finding {
	fn kind(&self) -> &'static str {
		match self {
			| Self::Backfilled { .. } => "backfilled-position",
			| Self::Unparsable { .. } => "unparsable-value",
		}
	}
}

impl fmt::Display for Finding {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			| Self::Backfilled { key, position } => write!(
				f,
				"private read marker at backfilled position {}: {}",
				PduCount::from_unsigned(*position),
				key.escape_ascii()
			),
			| Self::Unparsable { key } => {
				write!(f, "private read value cannot be read: {}", key.escape_ascii())
			},
		}
	}
}

fn classify(key: &[u8], value: &[u8]) -> Option<Finding> {
	match position(value) {
		| None => Some(Finding::Unparsable { key: KeyBuf::from_slice(key) }),
		| Some(position) => backfilled(position)
			.then(|| Finding::Backfilled { key: KeyBuf::from_slice(key), position }),
	}
}

/// Reads the position a value leads with.
///
/// The reader takes a marker's count from its leading eight bytes in both value
/// shapes, a bare count and a count followed by its timestamp.
fn position(value: &[u8]) -> Option<u64> {
	value
		.first_chunk()
		.copied()
		.map(u64::from_be_bytes)
}

fn backfilled(position: u64) -> bool { i64::try_from(position).is_err() }
