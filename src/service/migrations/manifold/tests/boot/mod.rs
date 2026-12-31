//! Tests the state migration through the startup ladder: across restarts, an
//! aborted read-back, a crash before the commit, and a refusing backstop.
//!
//! Each phase runs in its own process on one database, so a later phase reads
//! only what an earlier one left durable, as a restarted server would.

use std::iter::once;

use futures::FutureExt;
use serde_json::json;
use tuwunel_core::{Error, Result, result::NotFound, utils::TryReadyExt};

use super::{
	COPIED, CREATE, LINEAR, MALFORMED, META, SEEDED_BELOW, SKIPPED, STATE_MAPS, STATEDIFF,
	assert_reads_as_blobs, config, event_id, room, seed_room, seed_rooms, seed_store,
	seeded_pointer, skipping,
};
use crate::{
	Services,
	migrations::{
		FIX_PDU_MISSING_ROOM_ID,
		injectivity::{CACHE_CLEARED, MARKER as INJECTIVITY},
		manifold::{MARKER, legacy::encode::event},
		markers::{get as marker_payload, present as stamped, remove as remove_marker},
		migrations,
	},
	rooms::manifold::meta::{Kind, Meta},
	test_utils::{
		Crash, alice, caught, crash_at_write, failed_read, manifold_rows, phased_fixture, send,
	},
};

const LINEAGE: &[u8] = b"populate_userroomid_leftstate_table";

// A meta row no seed writes, as a crashed attempt could leave one.
const STALE: u64 = 9_999;

#[tokio::test]
async fn a_migrated_store_reads_its_state_after_a_restart() -> Result {
	let configs = |phase| match phase {
		| 3 => skipping().merge(("rocksdb.read_only", true)),
		| _ => config(),
	};

	let Some((phase, fixture)) = phased_fixture(4, configs).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	assert!(
		db["statehash_shortstatehash"].is_empty().await?,
		"phase {phase}: no digest row is written"
	);

	match phase {
		| 0 => {
			seed(services).await?;
			db["global"].insert(LINEAGE, b"");

			db.engine.sync()
		},
		| 1 => {
			migrations(services).await?;
			assert_published(services).await?;

			db.engine.sync()
		},
		| 2 => {
			assert_reads_as_blobs(services).await?;

			// As an older build leaves the version of a database it was made to open.
			services.globals.db.bump_database_version(17);
			plant_stale(services);
			migrations(services).await?;

			let version = services.globals.db.database_version().await;
			let stale = services.manifold.resolve(STALE).await?;

			assert!(stale.is_some(), "the marker keeps the step from clearing the maps again");
			assert_eq!(version, u64::MAX, "the version is recorded again");

			Ok(())
		},
		| _ => {
			migrations(services).await?;

			assert_reads_as_blobs(services).await
		},
	}
}

#[tokio::test]
async fn an_aborted_read_back_changes_nothing() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		seed(services).await?;
		db["global"].insert(LINEAGE, b"");

		return db.engine.sync();
	}

	services.manifold.meta_read.fail();

	let aborted = caught(migrations(services)).await;
	let failed_read = failed_read().to_string();

	assert!(
		aborted.as_ref().is_err_and(|error| {
			error.contains(&failed_read) && error.contains("No room points at migrated state")
		}),
		"the read-back aborts the step: {aborted:?}"
	);

	assert_eq!(services.globals.db.database_version().await, 17, "the version stays");

	for room_id in [LINEAR, COPIED, SKIPPED] {
		assert_eq!(pointer(services, room_id).await?, seeded(room_id), "{room_id} stays");
	}

	let global = &db["global"];
	let layout_absent = global
		.get(b"marker_layout")
		.map(|row| row.is_err())
		.await;

	let lineage_kept = global.get(LINEAGE).map(|row| row.is_ok()).await;
	let rung_loose = global
		.get(FIX_PDU_MISSING_ROOM_ID.name)
		.map(|row| row.is_ok())
		.await;

	assert!(!stamped(db, MARKER).await?, "the step's marker is absent");
	assert!(layout_absent, "the markers stay loose");
	assert!(lineage_kept, "the lineage key stays");
	assert!(rung_loose, "an earlier rung's marker stays loose");

	Ok(())
}

#[tokio::test]
async fn a_crash_before_the_commit_is_rebuilt() -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	match phase {
		| 0 => {
			seed(services).await?;

			plant_stale(services);

			db.engine.sync()
		},
		| 1 => {
			// The skipped room is built last, so every room's rows are durable at its write.
			let rows = [(META, 30_u64.to_be_bytes())];

			crash_at_write(services, &rows, Crash::After, migrations(services)).await
		},
		| _ => assert_rebuilt(services).await,
	}
}

#[tokio::test]
async fn the_backstop_refuses_before_the_repair() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		seed(services).await?;
		db["global"].remove(INJECTIVITY.name);
		db["global"].remove(CACHE_CLEARED.name);
		db["shortstatekey_statekey"].clear().await?;

		return db.engine.sync();
	}

	let refused = caught(migrations(services)).await;

	assert!(
		refused
			.as_ref()
			.is_err_and(|error| error.contains("shortstatekey_statekey")),
		"the backstop refuses the emptied dictionary: {refused:?}"
	);

	let repaired = marker_payload(db, INJECTIVITY).await?;

	assert_eq!(services.globals.db.database_version().await, 17, "the version stays");
	assert!(repaired.is_none(), "the repair did not run ahead of the backstop");

	for map in STATE_MAPS {
		assert!(db[map].is_empty().await?, "{map} holds nothing");
	}

	Ok(())
}

/// A create event stored without its room is given one before the state
/// migrates.
///
/// The step files a snapshot under the room its create event names, so ahead of
/// that repair it would leave out every snapshot no pointer names.
#[tokio::test]
async fn a_create_stored_without_its_room_is_repaired_before_the_step() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		let (create, create_id) = (101, event_id(101));
		let pdu = json!({ "event_id": create_id, "type": CREATE.1.0, "state_key": CREATE.1.1 });

		seed_store(services).await?;
		seed_room(services, LINEAR)?;
		db["eventid_outlierpdu"].remove(&create_id);
		event(db, create, &create_id, &pdu, Some((1, 5)));
		remove_marker(db, FIX_PDU_MISSING_ROOM_ID)?;

		return db.engine.sync();
	}

	migrations(services).await?;

	assert_reads_as_blobs(services).await?;
	assert_eq!(versions(services).await?, 3, "every snapshot of the room is placed");

	Ok(())
}

/// A room whose pointer names a snapshot the migration could not read stays as
/// it was, and an event sent there is refused.
///
/// Its room version cannot be read either, since that comes from the state the
/// pointer names. The snapshots its event rows name did migrate and still read.
#[tokio::test]
async fn a_local_send_in_a_skipped_room_refuses_and_writes_nothing() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let room_id = room(SKIPPED);

	if phase == 0 {
		seed(services).await?;

		let create = event_id(301);
		let state_lock = services.state.mutex.lock(room_id).await;

		services
			.state
			.set_forward_extremities(room_id, once(&*create), &state_lock)
			.await?;

		return db.engine.sync();
	}

	migrations(services).await?;

	let stored = db["roomid_version"].get(room_id).await;

	assert!(stored.is_missing(), "no stored version answers for the room");

	// The legacy reader panics on a snapshot this short and refuses a missing one.
	db[STATEDIFF].remove(&MALFORMED.to_be_bytes());

	let count = services.globals.current_count();
	let rows = manifold_rows(services, room_id).await?;
	let state_lock = services.state.mutex.lock(room_id).await;
	let content = json!({ "msgtype": "m.text", "body": "x" });
	let sent = send(services, room_id, alice(), content, &state_lock).await;
	let unreadable = matches!(
		&sent,
		Err(Error::InconsistentRoomState("non-create event for room of unknown version", _))
	);

	assert!(unreadable, "the room's state does not read: {sent:?}");

	assert_eq!(pointer(services, SKIPPED).await?, MALFORMED, "the pointer stays");
	for (handle, resolves) in [(MALFORMED, false), (30, true), (31, true)] {
		let version = services.manifold.resolve(handle).await?;

		assert_eq!(version.is_some(), resolves, "{handle}: {version:?}");
	}

	assert_eq!(manifold_rows(services, room_id).await?, rows, "no version is written");
	assert_eq!(services.globals.current_count(), count, "no position is drawn");

	Ok(())
}

async fn assert_published(services: &Services) -> Result {
	let db = &services.db;

	for room_id in [LINEAR, SKIPPED] {
		assert_eq!(pointer(services, room_id).await?, seeded(room_id), "{room_id} stays");
	}

	let copied = pointer(services, COPIED).await?;
	let lineage_deleted = db["global"]
		.get(LINEAGE)
		.map(|row| row.is_err())
		.await;

	assert!(copied > SEEDED_BELOW, "{COPIED} points at its copy: {copied}");
	assert!(stamped(db, MARKER).await?, "the step's marker is stamped");
	assert_eq!(services.globals.db.database_version().await, u64::MAX, "the version");
	assert!(lineage_deleted, "the lineage key is deleted");

	Ok(())
}

async fn assert_rebuilt(services: &Services) -> Result {
	assert!(!stamped(&services.db, MARKER).await?, "the crash came before the commit");
	assert_eq!(services.globals.db.database_version().await, 17, "the version stays");
	assert_eq!(pointer(services, COPIED).await?, 21, "{COPIED} stays");

	let built = services.manifold.resolve(30).await?;
	let stale = services.manifold.resolve(STALE).await?;

	assert!(built.is_some(), "the build's rows are durable");
	assert!(stale.is_none(), "the crashed attempt cleared before it built");

	migrations(services).await?;

	assert_eq!(
		versions(services).await?,
		11,
		"the ten readable handles and one copy, nothing left from the crashed attempt"
	);

	assert_reads_as_blobs(services).await
}

// A meta row no seed writes; only a clear of the meta map removes it.
fn plant_stale(services: &Services) {
	let stale = Meta { room_id: room(LINEAR), kind: Kind::Chain }.encode();

	services.db[META].insert(&STALE.to_be_bytes(), stale);
}

async fn seed(services: &Services) -> Result {
	seed_store(services).await?;
	seed_rooms(services)
}

async fn pointer(services: &Services, room_id: &'static str) -> Result<u64> {
	services
		.state
		.get_room_shortstatehash(room(room_id))
		.await
}

fn seeded(room_id: &'static str) -> u64 {
	seeded_pointer(room(room_id)).expect("the room has a seeded pointer")
}

// Version rows of the meta map; a group's tail row is one byte longer.
async fn versions(services: &Services) -> Result<usize> {
	services.db[META]
		.raw_keys()
		.ready_try_fold(0_usize, |versions, key| {
			Ok(versions.saturating_add(usize::from(key.len() == 8)))
		})
		.await
}
