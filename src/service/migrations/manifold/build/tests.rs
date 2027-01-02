mod head;
mod placement;
mod rooms;

use std::mem::replace;

use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools, utils::IterStream};
use tuwunel_database::deserialize_key;

use super::{Built, build_room};
use crate::{
	migrations::manifold::{
		legacy::Snapshot,
		sink::Sink,
		tests::{A, B, C, Cell},
	},
	rooms::manifold::{
		At, Current, Put, Row,
		key::{CurrentKey, MainKey, Position, decode_cell, encoded_cmp},
		meta::{Key, Kind, Meta},
	},
	test_utils::caught,
};

// A chain row as a build wrote it: its position, cell and event.
type ChainRow<'a> = (u64, (&'a str, &'a str), Option<u64>);

// A row without a cell is the version row.
pub(super) type CurrentRow<'a> = (Option<(&'a str, &'a str)>, u64);

/// A sink keeping every row and drawing positions from a counter.
pub(super) struct Recorded {
	pub(super) puts: Vec<Put>,
	pub(super) current: Vec<Current>,
	pub(super) next: u64,
}

impl Sink for Recorded {
	fn put(&mut self, put: Put) -> Result {
		self.puts.push(put);

		Ok(())
	}

	fn current(&mut self, current: Current) -> Result {
		self.current.push(current);

		Ok(())
	}

	fn position(&mut self) -> Result<u64> {
		let next = self.next.saturating_add(1);

		Ok(replace(&mut self.next, next))
	}

	fn room_done(&mut self) -> Result { Ok(()) }
}

/// Builds a room's snapshots into a recording sink whose draws start at
/// `next`.
///
/// A failed or panicking build reads as its message, so a case's own assertion
/// reports it.
pub(super) async fn recorded<Snapshots>(
	snapshots: Snapshots,
	pointer: Option<u64>,
	ceiling: u64,
	next: u64,
) -> (Result<Built, String>, Recorded)
where
	Snapshots: IntoIterator<Item = Snapshot>,
	Snapshots::IntoIter: Send,
{
	built_into(snapshots, pointer, None, ceiling, drawing(next)).await
}

/// Builds a room as [`recorded`] does, its pointer naming an adopted snapshot.
///
/// The adopted snapshot is none of the room's own, so it comes apart from
/// `snapshots`.
pub(super) async fn adopting<Snapshots>(
	snapshots: Snapshots,
	adopted: Snapshot,
	ceiling: u64,
	next: u64,
) -> (Result<Built, String>, Recorded)
where
	Snapshots: IntoIterator<Item = Snapshot>,
	Snapshots::IntoIter: Send,
{
	built_into(snapshots, Some(adopted.handle), Some(adopted), ceiling, drawing(next)).await
}

fn drawing(next: u64) -> Recorded {
	Recorded {
		puts: Vec::new(),
		current: Vec::new(),
		next,
	}
}

async fn built_into<Snapshots>(
	snapshots: Snapshots,
	pointer: Option<u64>,
	adopted: Option<Snapshot>,
	ceiling: u64,
	mut sink: Recorded,
) -> (Result<Built, String>, Recorded)
where
	Snapshots: IntoIterator<Item = Snapshot>,
	Snapshots::IntoIter: Send,
{
	let room_id = room_id!("!r:x");
	let snapshots = snapshots.into_iter().map(Ok).stream();
	let built =
		caught(build_room(room_id, snapshots, pointer, adopted, ceiling, &mut sink)).await;

	(built, sink)
}

/// A snapshot of the cells given, each with its event.
///
/// The builder takes cells in stored order, so the cells are sorted that way
/// whatever order they are given in.
pub(super) fn snapshot<Cells>(handle: u64, cells: Cells) -> Snapshot
where
	Cells: IntoIterator<Item = (Cell, u64)>,
{
	let state = cells
		.into_iter()
		.map(|((kind, state_key), event)| ((kind.into(), state_key.into()), event))
		.sorted_unstable_by(|(cell, _), (other, _)| encoded_cmp(cell, other))
		.collect();

	Snapshot { handle, state: Some(state), dropped: 0 }
}

pub(super) fn unreadable(handle: u64) -> Snapshot { Snapshot { handle, state: None, dropped: 0 } }

/// Each version's placement, read from the meta rows a build wrote, in the
/// order written.
pub(super) fn placements(puts: &[Put]) -> Vec<(u64, At)> {
	puts.iter()
		.filter_map(|put| match put {
			| Put::Meta(Row { key, value }) => Some(placement(key, value)),
			| _ => None,
		})
		.collect()
}

/// Each chain row a build wrote, in the order written.
pub(super) fn chain_rows(puts: &[Put]) -> Vec<ChainRow<'_>> {
	puts.iter()
		.filter_map(|put| match put {
			| Put::Main(Row { key, value }) => Some(chain_row(key, value)),
			| _ => None,
		})
		.collect()
}

/// Each current state row a build wrote, in the order written.
///
/// A build writes whole states, so a row deleting a cell fails the test.
pub(super) fn current_state(rows: &[Current]) -> Vec<CurrentRow<'_>> {
	rows.iter().map(current_row).collect()
}

fn current_row(current: &Current) -> CurrentRow<'_> {
	match current {
		| Current::Removed(key) => panic!("a build removes no cell: {key:?}"),
		| Current::Version(Row { value, .. }) => (None, u64::from_be_bytes(*value)),
		| Current::Cell(Row { key, value }) => {
			let (_, kind, state_key): CurrentKey<'_> =
				deserialize_key(key).expect("a current state cell's key decodes");

			(Some((kind, state_key)), u64::from_be_bytes(*value))
		},
	}
}

fn placement(key: &[u8], value: &[u8]) -> (u64, At) {
	let Ok(Key::Version(handle)) = Key::decode(key) else {
		panic!("a meta row's key names a version");
	};

	let Meta { kind, .. } = Meta::decode(value).expect("a meta row's value decodes");
	let at = match kind {
		| Kind::Chain => At::Chain(handle),
		| Kind::Side { group, anchor } => At::Side { group, position: handle, anchor },
	};

	(handle, at)
}

fn chain_row<'a>(key: &'a [u8], value: &[u8]) -> ChainRow<'a> {
	let (_, kind, state_key, Position(position)): MainKey<'a> =
		deserialize_key(key).expect("a chain row's key decodes");

	let event = decode_cell(value).expect("a chain row's value decodes");

	(position, (kind, state_key), event)
}
