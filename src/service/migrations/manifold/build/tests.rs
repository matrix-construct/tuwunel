mod head;
mod placement;
mod rooms;

use std::mem::replace;

use futures::Stream;
use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools, utils::IterStream};
use tuwunel_database::deserialize_key;

use super::{Built, build_room};
use crate::{
	migrations::manifold::{legacy::Snapshot, sink::Sink},
	rooms::manifold::{
		At, Put, Row,
		key::{MainKey, Position, decode_cell, encoded_cmp},
		meta::{Key, Kind, Meta},
	},
	test_utils::caught,
};

pub(super) type Cell = (&'static str, &'static str);

// A chain row as a build wrote it: its position, cell and event.
type ChainRow<'a> = (u64, (&'a str, &'a str), Option<u64>);

// Three cells stored in the order `C`, `B`, `A`, the reverse of their tuple
// order: a type sorts after its extensions, and an empty state key last in its
// type.
pub(super) const A: Cell = ("m.room.member", "");
pub(super) const B: Cell = ("m.room.member", "a");
pub(super) const C: Cell = ("m.room.member_x", "a");

/// A sink keeping every row and drawing positions from a counter.
pub(super) struct Recorded {
	pub(super) puts: Vec<Put>,
	pub(super) next: u64,
}

impl Sink for Recorded {
	fn put(&mut self, put: Put) -> Result {
		self.puts.push(put);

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
	let snapshots = snapshots.into_iter().map(Ok).stream();
	let sink = Recorded { puts: Vec::new(), next };

	built_into(snapshots, pointer, ceiling, sink).await
}

async fn built_into<Snapshots>(
	snapshots: Snapshots,
	pointer: Option<u64>,
	ceiling: u64,
	mut sink: Recorded,
) -> (Result<Built, String>, Recorded)
where
	Snapshots: Stream<Item = Result<Snapshot>> + Send,
{
	let built =
		caught(build_room(room_id!("!r:x"), snapshots, pointer, ceiling, &mut sink)).await;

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
