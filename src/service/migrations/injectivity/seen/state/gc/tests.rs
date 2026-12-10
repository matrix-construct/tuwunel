use ruma::{OwnedRoomId, owned_room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Cbor, Database, serialize_to_vec};

use super::{collect, row};
use crate::{
	integrity::short_ids::gc::{CONNECTIONS, ROOTS, inspect},
	rooms::state::event_row::State as EventState,
	sync::{Connection, Room},
	test_utils::fixture,
};

#[tokio::test]
async fn fresh_roots_protect_ancestors_and_unreachable_children_are_collected() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let statediff = &db["shortstatehash_statediff"];
	let roots = [
		(ROOTS[0], &b"!room:example.org"[..]),
		(ROOTS[1], &90_u64.to_be_bytes()[..]),
		(ROOTS[2], &b"$event:example.org"[..]),
		(ROOTS[3], &[1_u8; 32][..]),
	];

	let chains = [(1_u64, 2_u64), (3, 4), (5, 6), (7, 8)];

	for ((column, key), (parent, child)) in roots.into_iter().zip(chains) {
		statediff.insert(&parent.to_be_bytes(), 0_u64.to_be_bytes());
		statediff.insert(&child.to_be_bytes(), parent.to_be_bytes());
		db[column].insert(key, child.to_be_bytes());
	}

	unreachable_chain(db);

	assert_eq!(inspect(services).await?.unfinished.len(), 3);
	let collected = collect(services).await?;

	assert_eq!(collected.deleted, 3);
	assert!(collected.unfinished.is_empty());
	assert!(!collected.unknown);
	assert_retained(db, 1..=8).await?;
	assert_collected(db, [10, 20, 30]).await?;

	for ((column, key), (_, child)) in roots.into_iter().zip(chains) {
		db[column].insert(key, [child.to_be_bytes().as_slice(), b"tail"].concat());
	}

	unreachable_chain(db);

	let collected = collect(services).await?;

	assert_eq!(collected.deleted, 3);
	assert!(collected.unknown, "readable malformed root tails remain unfinished");
	assert_retained(db, 1..=8).await?;
	assert_collected(db, [10, 20, 30]).await?;

	statediff.insert(&40_u64.to_be_bytes(), 41_u64.to_be_bytes());
	statediff.insert(&41_u64.to_be_bytes(), 40_u64.to_be_bytes());
	assert!(collect(services).await?.unknown, "a valid-framed cycle remains unfinished");
	assert_retained(db, [40, 41]).await?;

	statediff.insert(&30_u64.to_be_bytes(), 0_u64.to_be_bytes());
	statediff.insert(&20_u64.to_be_bytes(), [20_u64.to_be_bytes(), [1; 8]].concat());
	statediff.insert(b"invalid", 30_u64.to_be_bytes());
	assert_eq!(
		collect(services).await?.deleted,
		0,
		"readable parent of an invalid key retains its ancestor"
	);

	assert!(row(db, 30).await?.is_some());
	assert!(inspect(services).await?.unknown);

	statediff.remove(b"invalid");
	db[ROOTS[3]].insert(b"unknown", b"short");
	let collected = collect(services).await?;

	assert!(collected.unknown);
	assert_eq!(collected.deleted, 0);
	assert!(row(db, 30).await?.is_some());
	Ok(())
}

/// An event's row that records the state after its event holds both states,
/// and their ancestors, from collection.
///
/// A 17-byte row is well formed only with its separator at offset 8.
#[tokio::test]
async fn long_event_rows_hold_both_snapshots() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let statediff = &db["shortstatehash_statediff"];
	let event = 90_u64.to_be_bytes();

	for (parent, child) in [(1_u64, 2_u64), (3, 4)] {
		statediff.insert(&parent.to_be_bytes(), 0_u64.to_be_bytes());
		statediff.insert(&child.to_be_bytes(), parent.to_be_bytes());
	}

	db[ROOTS[1]].insert(&event, EventState { before: 2, after: Some(4) }.encode());
	unreachable_chain(db);

	assert!(!inspect(services).await?.unknown, "a long event row is well formed");

	let collected = collect(services).await?;

	assert_eq!(collected.deleted, 3, "only the unreachable chain is collected");
	assert!(!collected.unknown, "nothing is left unknown");
	assert_retained(db, 1..=4).await?;
	assert_collected(db, [10, 20, 30]).await?;

	let unseparated = [2_u64.to_be_bytes().as_slice(), &[0], &4_u64.to_be_bytes()].concat();

	db[ROOTS[1]].insert(&event, unseparated);

	assert!(
		inspect(services).await?.unknown,
		"a long row without its separator is malformed"
	);

	Ok(())
}

#[tokio::test]
async fn sync_connection_handles_protect_their_states() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let statediff = &db["shortstatehash_statediff"];
	let held = connection([(owned_room_id!("!held:example.org"), 51)])?;
	let unresolved = connection([(owned_room_id!("!unresolved:example.org"), 0)])?;

	statediff.insert(&50_u64.to_be_bytes(), 0_u64.to_be_bytes());
	statediff.insert(&51_u64.to_be_bytes(), 50_u64.to_be_bytes());
	db[CONNECTIONS].insert(b"held", held);
	db[CONNECTIONS].insert(b"unresolved", unresolved);
	unreachable_chain(db);

	let collected = collect(services).await?;

	assert!(!collected.unknown, "a handle of 0 names no state");
	assert_eq!(collected.deleted, 3);
	assert_retained(db, [50, 51]).await?;
	assert_collected(db, [10, 20, 30]).await?;

	db[CONNECTIONS].insert(b"undecodable", b"\xFF");
	unreachable_chain(db);

	let collected = collect(services).await?;

	assert!(collected.unknown, "an undecodable connection stops collection");
	assert_eq!(collected.deleted, 0);
	assert_retained(db, [10, 20, 30, 50, 51]).await
}

fn connection(handles: impl IntoIterator<Item = (OwnedRoomId, u64)>) -> Result<Vec<u8>> {
	let rooms = handles
		.into_iter()
		.map(|(room_id, shortstatehash)| (room_id, Room { shortstatehash, ..Default::default() }))
		.collect();

	serialize_to_vec(Cbor(Connection { rooms, ..Default::default() }))
}

fn unreachable_chain(db: &Database) {
	for (id, parent) in [(30_u64, 0_u64), (20, 30), (10, 20)] {
		db["shortstatehash_statediff"].insert(&id.to_be_bytes(), parent.to_be_bytes());
	}
}

async fn assert_retained(db: &Database, ids: impl IntoIterator<Item = u64>) -> Result {
	for id in ids {
		assert!(row(db, id).await?.is_some(), "shortstatehash {id} is retained");
	}

	Ok(())
}

async fn assert_collected(db: &Database, ids: impl IntoIterator<Item = u64>) -> Result {
	for id in ids {
		assert!(row(db, id).await?.is_none(), "shortstatehash {id} is collected");
	}

	Ok(())
}
