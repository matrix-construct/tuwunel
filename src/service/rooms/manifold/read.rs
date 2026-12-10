//! Reads of a room's state at a version.
//!
//! A handle names its version through the meta map, and a handle with no meta
//! row is a miss. A chain version reads the main map at its position; a side
//! version reads its group's rows over its anchor's. An empty value marks an
//! absent cell, and a row a read lands on that does not decode is an error,
//! never an absence.

mod chain;
mod delta;
mod resolve;
mod side;

use std::sync::Arc;

use futures::{TryStreamExt, pin_mut};
use serde::Serialize;
use tuwunel_core::{Err, Result};
use tuwunel_database::{KeyBuf, KeyVal, Map, serialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

pub use self::resolve::{At, Version};
use super::key::decode_cell;

// A group's newest row for a cell at a position: `None` marks it absent.
type Entry<K = TypeStateKey> = (K, Option<ShortEventId>);

/// The answer of a cell's run at a position.
///
/// `None` when the run holds no row at or before the position; `Some(None)`
/// when that row marks the cell absent there.
type RunHead = Option<Option<ShortEventId>>;

const POSITION_BYTES: usize = size_of::<u64>();

/// Serializes a manifold key or prefix.
///
/// The codec refuses no tuple of room ids, names, integers, positions and
/// `Interfix`, so a failure is a defect and panics.
fn key_buf<K: Serialize>(key: K) -> KeyBuf {
	serialize_key(key).expect("a manifold key always serializes")
}

/// Reads the newest row at or before a key's position, in the key's own run.
///
/// One forward seek: the first row at or after the key answers when it starts
/// with the key's run.
async fn run_head(map: &Arc<Map>, key: &[u8]) -> Result<RunHead> {
	let run = run_of(key);
	let rows = map.raw_stream_from(key);

	pin_mut!(rows);
	rows.try_next()
		.await?
		.filter(|(found, _)| run.is_some_and(|run| found.starts_with(run)))
		.map(|row| run_value(row, key.len()))
		.transpose()
}

/// Returns a key without its position: the run it belongs to.
///
/// `None` for a key shorter than a position.
fn run_of(key: &[u8]) -> Option<&[u8]> {
	key.split_last_chunk::<POSITION_BYTES>()
		.map(|(run, _)| run)
}

/// Decodes the value of a row in a key's run; `None` when the row marks the
/// cell absent.
///
/// A row whose key starts with the run but whose length differs from the
/// key's is a database error, as is a value neither empty nor eight bytes long.
fn run_value((found, value): KeyVal<'_>, len: usize) -> Result<Option<ShortEventId>> {
	if found.len() != len {
		return Err!(Database("A row in a cell's run has a key of the wrong length."));
	}

	decode_cell(value)
}

/// Decodes a row's value.
///
/// An empty value marks the cell absent and decodes to `None`.
fn row_value((_, value): KeyVal<'_>) -> Result<Option<ShortEventId>> { decode_cell(value) }
