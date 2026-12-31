//! Tests the short id repair and the state migration in one start, the repair
//! first.
//!
//! The repair collects every snapshot nothing names, so one that only a sync
//! connection names must outlive it to migrate. The migration places a room's
//! snapshots by their create event, so a damaged short id must be mended first.

use ruma::events::StateEventType;
use serde_json::Value as JsonValue;
use tuwunel_core::{Result, utils::result::NotFound};

use super::{
	A, B, CREATE, LINEAR, assert_reads_as_blobs, config, event_id, layered, migrated_state, room,
	seed_room, seed_store, stored,
};
use crate::{
	Services,
	migrations::{
		injectivity::{CACHE_CLEARED, MARKER as INJECTIVITY},
		manifold::{
			MARKER,
			legacy::{
				Cells,
				encode::{Entries, connection},
			},
		},
		markers::{get as marker_payload, present as stamped, remove_each as remove_markers},
		migrations,
	},
	test_utils::phased_fixture,
};

// The short id of the room's create event.
const CREATED: u64 = 101;

#[tokio::test]
async fn a_sync_held_snapshot_survives_the_repair_and_migrates() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = room(LINEAR);

	if phase == 0 {
		seed_unrepaired(services).await?;

		let create = (CREATE.0, CREATED);
		let parent = (10, Entries::from([create, (2, 11)]));

		stored(db, room_id, 113, A);
		stored(db, room_id, 115, A);
		layered(db, create, Some(&parent), (13, &[(2, 113)]));
		layered(db, create, Some(&parent), (15, &[(2, 115)]));

		// Each is named by its connection alone, and the second was never written.
		for (key, handle) in [(b"c1", 13), (b"c2", 14), (b"c3", 15)] {
			connection(db, key, [(room_id, handle)])?;
		}

		return db.engine.sync();
	}

	assert_ladder_repairs(services).await?;

	for (handle, member) in [(13, 113), (15, 115)] {
		assert_eq!(
			migrated_state(services, handle).await?,
			Some(leaf(member)),
			"the snapshot {handle} a connection holds migrates"
		);
	}

	let unwritten = services.manifold.resolve(14).await?;

	assert!(unwritten.is_none(), "a handle without a snapshot resolves to no neighbour");

	for (handle, readable) in [(13, true), (14, false), (15, true)] {
		let create = services
			.state_accessor
			.state_get_id(handle, &StateEventType::RoomCreate, "")
			.await;

		assert_eq!(create.is_ok(), readable, "the delta base {handle} reads: {create:?}");
	}

	assert_reads_as_blobs(services).await
}

// One room with every event its cells name stored, and no record of a repair.
async fn seed_unrepaired(services: &Services) -> Result {
	let db = &services.db;

	seed_store(services).await?;
	seed_room(services, LINEAR)?;

	for (n, cell) in [(11, A), (12, A), (13, B)] {
		stored(db, room(LINEAR), n, cell);
	}

	remove_markers(db, [INJECTIVITY, CACHE_CLEARED])
}

// A settlement or a repair that left residue records another status, a fresh database the same.
async fn assert_ladder_repairs(services: &Services) -> Result {
	let db = &services.db;

	assert!(!stamped(db, INJECTIVITY).await?, "no outcome is recorded ahead of the repair");

	migrations(services).await?;

	let record = marker_payload(db, INJECTIVITY)
		.await?
		.expect("the repair records its outcome");

	let record: JsonValue = serde_json::from_slice(&record)?;

	assert_eq!(record["status"], "clean", "the full repair leaves nothing: {record}");

	Ok(())
}

// The room's create, then its member cell, in stored order.
fn leaf(member: u64) -> Cells {
	[(CREATE.1, CREATED), (A, member)]
		.map(|((kind, key), event)| ((kind.into(), key.into()), event))
		.into()
}

#[tokio::test]
async fn damaged_short_ids_are_repaired_before_the_state_migrates() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let forward = &db["eventid_shorteventid"];
	let reverse = &db["shorteventid_eventid"];
	let [created, winner, alias] = [CREATED, 900, 901].map(u64::to_be_bytes);

	if phase == 0 {
		seed_unrepaired(services).await?;

		forward.insert(b"$alias:localhost", winner);
		reverse.insert(&winner, b"$alias:localhost");
		reverse.insert(&alias, b"$alias:localhost");
		reverse.remove(&created);

		return db.engine.sync();
	}

	assert_ladder_repairs(services).await?;

	assert!(reverse.get(&alias).await.is_missing(), "the unused alias is deleted");
	assert_eq!(&*reverse.get(&winner).await?, b"$alias:localhost", "its winner stays");
	assert_eq!(
		&*reverse.get(&created).await?,
		event_id(CREATED).as_bytes(),
		"the create's missing row is written again"
	);

	for handle in [10, 11, 12] {
		let version = services.manifold.resolve(handle).await?;

		assert!(version.is_some(), "{handle} is placed by the create event the repair mended");
	}

	assert!(stamped(db, MARKER).await?, "the step ran after the repair");

	assert_reads_as_blobs(services).await
}
