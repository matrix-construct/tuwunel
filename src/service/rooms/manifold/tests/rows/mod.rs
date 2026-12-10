//! Writes an oracle's versions into the manifold's maps.
//!
//! Read tests store an oracle's rows this way, then compare what the reads
//! answer with the oracle's own state.

use ruma::RoomId;
use tuwunel_core::Result;
use tuwunel_database::{Interfix, serialize_key};

use super::oracle::{Edit, Index, Oracle};
use crate::rooms::manifold::{
	Service,
	index::{Changed, Value as IndexValue},
	key::{IndexKey, MainKey, Position, SideKey, encode_cell},
	meta::{Kind, Meta, TailKey, encode_tail},
};

/// Writes every version an oracle holds into the manifold's maps.
///
/// Chain cell rows go to the main map and each chain version gets an index
/// row; side cell rows go to the side map under their group. Every version gets
/// its meta row, and each continued group its tail row.
pub(crate) fn store(manifold: &Service, oracle: &Oracle) -> Result {
	oracle
		.handles()
		.try_for_each(|handle| store_version(manifold, oracle, handle))?;

	oracle
		.tails()
		.try_for_each(|(group, tail)| store_tail(manifold, group, tail))
}

fn store_version(manifold: &Service, oracle: &Oracle, handle: u64) -> Result {
	let room_id = oracle.room_id();
	let kind = oracle.kind(handle);

	oracle
		.rows(handle)
		.iter()
		.try_for_each(|row| store_row(manifold, room_id, kind, handle, row))?;

	if kind == Kind::Chain {
		store_index(manifold, oracle, handle)?;
	}

	let meta = Meta { room_id, kind }.encode();

	manifold
		.db
		.shortstatehash_statemeta
		.insert(&handle.to_be_bytes(), meta);

	Ok(())
}

fn store_row(
	manifold: &Service,
	room_id: &RoomId,
	kind: Kind,
	handle: u64,
	((event_type, state_key), event): &Edit,
) -> Result {
	let db = &manifold.db;
	let event_type = event_type.to_cow_str();
	let value = encode_cell(*event);

	match kind {
		| Kind::Chain => {
			let key: MainKey<'_> = (room_id, &event_type, state_key, Position(handle));

			db.roomcellposition_shorteventid
				.insert(&serialize_key(key)?, value);
		},
		| Kind::Side { group, .. } => {
			let key: SideKey<'_> = (room_id, group, &event_type, state_key, Position(handle));

			db.roomgroupcellposition_shorteventid
				.insert(&serialize_key(key)?, value);
		},
	}

	Ok(())
}

fn store_index(manifold: &Service, oracle: &Oracle, handle: u64) -> Result {
	let cells = oracle
		.rows(handle)
		.iter()
		.map(|((event_type, state_key), _)| (event_type.to_cow_str(), state_key.as_str()));

	let changed = match oracle.index(handle) {
		| Index::Sparse => Changed::encode(cells),
		| Index::Dense => IndexValue::new(),
	};

	let key: IndexKey<'_> = (oracle.room_id(), Position(handle));

	manifold
		.db
		.roomposition_changedcells
		.insert(&serialize_key(key)?, changed);

	Ok(())
}

fn store_tail(manifold: &Service, group: u64, tail: u64) -> Result {
	let key: TailKey = (group, Interfix);

	manifold
		.db
		.shortstatehash_statemeta
		.insert(&serialize_key(key)?, encode_tail(tail));

	Ok(())
}
