mod rows;
mod versions;

use std::collections::BTreeMap;

use futures::TryFutureExt;
use ruma::RoomId;
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{KeyBuf, serialize_key};
use tuwunel_matrix::TypeStateKey;

use super::{rows::POINTER, versions::META, walk};
use crate::{
	Services,
	rooms::manifold::{
		index::{Changed, Value as IndexValue},
		key::{IndexKey, MainKey, Position, SideKey},
		meta::{Kind, Meta},
		tests::{oracle::Oracle, rows::store},
	},
};

type Counts = BTreeMap<&'static str, u64>;

// A walk's counts, or its failure as text, so a case asserts the whole result.
type Walked = Result<Counts, String>;

/// Builds a fixture config with no admin room.
///
/// The admin room's legacy state would leave a pointer at a handle the manifold
/// does not hold, which the walk reports.
fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

async fn counts(services: &Services) -> Walked {
	walk(services, 8)
		.map_ok(|summary| summary.counts)
		.map_err(|error| error.to_string())
		.await
}

fn found<const KINDS: usize>(counts: [(&'static str, u64); KINDS]) -> Walked {
	Ok(Counts::from(counts))
}

fn stored(services: &Services, room_id: &RoomId) -> Result<Oracle> {
	let oracle = Oracle::random(room_id, 1000, 1, 200);

	store(&services.manifold, &oracle)?;
	Ok(oracle)
}

fn point(services: &Services, oracle: &Oracle) {
	let newest = oracle
		.chain_at(u64::MAX)
		.expect("the history holds a chain version");

	services.db[POINTER].insert(oracle.room_id().as_bytes(), newest.to_be_bytes());
}

fn restore_meta(services: &Services, oracle: &Oracle, handle: u64) {
	put_meta(services, handle, oracle.room_id(), oracle.kind(handle));
}

fn put_meta(services: &Services, handle: u64, room_id: &RoomId, kind: Kind) {
	services.db[META].insert(&handle.to_be_bytes(), Meta { room_id, kind }.encode());
}

fn main_key(room_id: &RoomId, (kind, state_key): &TypeStateKey, position: u64) -> Result<KeyBuf> {
	let key: MainKey<'_> = (room_id, &kind.to_cow_str(), state_key, Position(position));

	serialize_key(key)
}

fn side_key(
	room_id: &RoomId,
	group: u64,
	(kind, state_key): &TypeStateKey,
	position: u64,
) -> Result<KeyBuf> {
	let key: SideKey<'_> = (room_id, group, &kind.to_cow_str(), state_key, Position(position));

	serialize_key(key)
}

fn index_key(room_id: &RoomId, position: u64) -> Result<KeyBuf> {
	let key: IndexKey<'_> = (room_id, Position(position));

	serialize_key(key)
}

/// Encodes a sparse index row naming `cells` in their order.
///
/// A cell given twice is named twice, as a damaged row may name it.
fn index_value<'a, Cells>(cells: Cells) -> IndexValue
where
	Cells: IntoIterator<Item = &'a TypeStateKey>,
{
	let cells = cells
		.into_iter()
		.map(|(kind, state_key)| (kind.to_cow_str(), state_key.as_str()));

	Changed::encode(cells)
}
