//! The rows a state version writes, by map, with their keys and values
//! serialized, and the rows of a room's current state.
//!
//! [`version_rows`] builds every row of a version and [`current_rows`] every
//! row that brings a current state to a version, so each is written the same way
//! whoever writes it.

#[cfg(test)]
mod tests;

use std::iter::{once, once_with};

use ruma::RoomId;
use tuwunel_core::{implement, smallvec::SmallVec};
use tuwunel_database::{Interfix, KeyBuf, Map, Txn};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use crate::rooms::{
	manifold::{
		At, Service,
		index::{Changed, Value as IndexValue},
		key::{
			CellValue, CurrentKey, CurrentVersionKey, IndexKey, MainKey, Position, SideKey,
			encode_cell, encoded_cmp, key_buf,
		},
		meta::{Kind, Meta, TailKey, Value as MetaValue, encode_tail},
	},
	short::ShortStateHash,
};

/// A cell's change in a new version.
///
/// The cell holds the event, or is absent at the version when it is `None`.
pub type Change = (TypeStateKey, Option<ShortEventId>);

/// A version's changes.
///
/// They are in stored cell order, each cell once; one change is the common
/// case.
pub(super) type Changes = SmallVec<[Change; 1]>;

/// A row a version writes, its key and value serialized for its map.
///
/// The variant names the map the row is staged in; a tail row shares the meta
/// map with the meta rows.
#[derive(Debug)]
pub enum Put {
	/// A cell's value at a chain version.
	Main(Row<CellValue>),

	/// A cell's value at a side version.
	Side(Row<CellValue>),

	/// The cells a chain version changed.
	Index(Row<IndexValue>),

	/// A version's room and kind, under its handle.
	Meta(Row<MetaValue>),

	/// A continued group's newest position, under the group.
	Tail(Row<[u8; 8]>),
}

/// A row's key and value as written.
///
/// Both are the bytes stored, so a sink sizes or stages the row without a
/// codec.
#[derive(Debug)]
pub struct Row<Value> {
	/// The serialized key.
	pub key: KeyBuf,

	/// The value as stored.
	pub value: Value,
}

/// A row of a room's current state to write or delete, serialized.
///
/// Every kind shares the current state's map.
#[derive(Debug)]
pub enum Current {
	/// A present cell's event.
	Cell(Row<[u8; 8]>),

	/// The handle of the version the room's current cells are the state of.
	Version(Row<[u8; 8]>),

	/// The key of a cell to delete, which the version leaves absent.
	Removed(KeyBuf),
}

/// Yields every row a version writes: its cells, its index row on the chain,
/// its meta row, and a continuation's tail row.
///
/// The changes are in stored cell order, each cell once; a change of `None`
/// writes the cell's absence. A chain version with no change still writes an
/// index row naming none. Each row is built only as the walk reaches it.
pub fn version_rows<'a>(
	room_id: &'a RoomId,
	at: At,
	changes: &'a [Change],
) -> impl Iterator<Item = Put> + Send + 'a {
	debug_assert!(
		changes.is_sorted_by(|(a, _), (b, _)| encoded_cmp(a, b).is_lt()),
		"a version's changes are in stored order, each cell once",
	);

	changes
		.iter()
		.map(move |(cell, event)| cell_row(room_id, at, cell, *event))
		.chain(once(()).filter_map(move |()| index_row(room_id, at, changes)))
		.chain(once_with(move || meta_row(room_id, at)))
		.chain(once(()).filter_map(move |()| tail_row(at)))
}

/// Yields the rows that bring a room's current state to a version: its version
/// row, then one per cell given.
///
/// A room with no current state needs every present cell of the version, and one
/// at the version's parent only the cells that changed. A cell without an event
/// is absent, and its row goes. Cells follow in the order given.
pub fn current_rows<'a, Cells>(
	room_id: &'a RoomId,
	version: ShortStateHash,
	cells: Cells,
) -> impl Iterator<Item = Current> + Send + 'a
where
	Cells: IntoIterator<Item = (&'a TypeStateKey, Option<ShortEventId>)>,
	Cells::IntoIter: Send + 'a,
{
	let cells = cells
		.into_iter()
		.map(move |(cell, event)| current_cell_row(room_id, cell, event));

	once_with(move || current_version_row(room_id, version)).chain(cells)
}

/// Stages rows in their maps, in the order given.
///
/// Returns the caller's write with the rows added, for more rows or its commit.
#[implement(Service)]
pub fn stage_rows<Rows>(&self, txn: Txn, rows: Rows) -> Txn
where
	Rows: IntoIterator<Item = Put>,
{
	rows.into_iter()
		.fold(txn, |txn, put| self.stage_put(txn, put))
}

/// Stages one row in its map.
///
/// Returns the caller's write with the row added, for more rows or its commit.
#[implement(Service)]
pub fn stage_put(&self, txn: Txn, put: Put) -> Txn {
	let db = &self.db;

	match put {
		| Put::Main(row) => inserted(txn, &db.roomcellposition_shorteventid, row),
		| Put::Side(row) => inserted(txn, &db.roomgroupcellposition_shorteventid, row),
		| Put::Index(row) => inserted(txn, &db.roomposition_changedcells, row),
		| Put::Meta(row) => inserted(txn, &db.shortstatehash_statemeta, row),
		| Put::Tail(row) => inserted(txn, &db.shortstatehash_statemeta, row),
	}
}

/// Adds a row to a write.
///
/// A later row under the same key in the write replaces it.
pub(in crate::rooms::manifold) fn inserted<Value>(
	mut txn: Txn,
	map: &Map,
	Row { key, value }: Row<Value>,
) -> Txn
where
	Value: AsRef<[u8]>,
{
	txn.insert_raw(map, key, value);
	txn
}

/// Adds the delete of a key to a write, whether or not a row is there.
///
/// A later row under the same key in the write stands.
pub(in crate::rooms::manifold) fn removed(mut txn: Txn, map: &Map, key: impl AsRef<[u8]>) -> Txn {
	txn.del_raw(map, key);
	txn
}

fn cell_row(
	room_id: &RoomId,
	at: At,
	(kind, state_key): &TypeStateKey,
	event: Option<ShortEventId>,
) -> Put {
	let kind = kind.to_cow_str();
	let value = encode_cell(event);

	match at {
		| At::Chain(position) => {
			let key = key_buf::<MainKey<'_>>((room_id, &kind, state_key, Position(position)));

			Put::Main(Row { key, value })
		},
		| At::Side { group, position, .. } => {
			let key =
				key_buf::<SideKey<'_>>((room_id, group, &kind, state_key, Position(position)));

			Put::Side(Row { key, value })
		},
	}
}

/// Builds a chain version's index row from its changes, in their order, so the
/// encoder's caps stop the walk; a side version has none.
fn index_row(room_id: &RoomId, at: At, changes: &[Change]) -> Option<Put> {
	let At::Chain(position) = at else {
		return None;
	};

	let cells = changes
		.iter()
		.map(|((kind, state_key), _)| (kind.to_cow_str(), state_key.as_str()));

	let key = key_buf::<IndexKey<'_>>((room_id, Position(position)));

	Some(Put::Index(Row { key, value: Changed::encode(cells) }))
}

/// Builds a version's meta row, keyed by its handle as `resolve` reads it.
fn meta_row(room_id: &RoomId, at: At) -> Put {
	let (handle, kind) = match at {
		| At::Chain(position) => (position, Kind::Chain),
		| At::Side { group, position, anchor } => (position, Kind::Side { group, anchor }),
	};

	let key = key_buf(handle);
	let value = Meta { room_id, kind }.encode();

	Put::Meta(Row { key, value })
}

/// Builds a continuation's tail row.
///
/// A group's first version writes none: a group with no tail row has its own
/// id as its tail.
fn tail_row(at: At) -> Option<Put> {
	match at {
		| At::Side { group, position, .. } if position != group => {
			let key = key_buf::<TailKey>((group, Interfix));

			Some(Put::Tail(Row { key, value: encode_tail(position) }))
		},
		| _ => None,
	}
}

fn current_version_row(room_id: &RoomId, version: ShortStateHash) -> Current {
	let key = key_buf::<CurrentVersionKey<'_>>((room_id, Interfix));

	Current::Version(Row { key, value: version.to_be_bytes() })
}

fn current_cell_row(
	room_id: &RoomId,
	(kind, state_key): &TypeStateKey,
	event: Option<ShortEventId>,
) -> Current {
	let kind = kind.to_cow_str();
	let key = key_buf::<CurrentKey<'_>>((room_id, &kind, state_key));

	match event {
		| Some(event) => Current::Cell(Row { key, value: event.to_be_bytes() }),
		| None => Current::Removed(key),
	}
}
