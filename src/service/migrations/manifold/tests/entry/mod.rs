//! Tests the state migration's entry gates through the startup ladder.
//!
//! A start that skips migrations is refused while the step is pending. A
//! database without users is stamped fresh only when it holds no legacy state
//! and no other server owns it, since a fresh stamp would leave that state
//! behind or take the other server's database.

use tuwunel_core::Result;

use super::{STATE_MAPS, assert_reads_as_blobs, config, seed_rooms, seed_store, skipping};
use crate::{
	migrations::{
		MARKERS, SERVER_NAME_KEY, legacy_fresh,
		manifold::MARKER,
		marker_present,
		markers::{present as stamped, stamp as stamp_marker},
		migrations,
	},
	test_utils::{caught, fixture, phased_fixture, refuses},
};

#[tokio::test]
async fn a_pending_migration_refuses_a_start_skipping_migrations() -> Result {
	let configs = |phase| match phase {
		| 0 => config(),
		| 1 => skipping().merge(("rocksdb.read_only", true)),
		| _ => skipping(),
	};

	let Some((phase, fixture)) = phased_fixture(3, configs).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		seed_store(services).await?;
		seed_rooms(services)?;

		return db.engine.sync();
	}

	let pending = caught(migrations(services)).await;

	assert!(
		refuses(&pending, "database_migrations"),
		"phase {phase} names the option: {pending:?}"
	);
	assert!(
		refuses(&pending, "read-only"),
		"phase {phase} words the read-only start: {pending:?}"
	);

	if phase == 1 {
		return Ok(());
	}

	stamp_marker(db, MARKER).await?;

	let migrated = caught(migrations(services)).await;

	assert_eq!(migrated, Ok(()), "the step's marker lets the start pass");

	Ok(())
}

#[tokio::test]
async fn a_store_without_users_owned_elsewhere_is_refused() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	services.globals.db.bump_database_version(17);
	global.insert(SERVER_NAME_KEY, "other.example");

	let refused = caught(migrations(services)).await;
	let stamped = marker_present(services, MARKERS[0]).await?;

	assert!(refuses(&refused, "other.example"), "another server's store: {refused:?}");
	assert_eq!(&*global.get(SERVER_NAME_KEY).await?, b"other.example", "the stamp stays");
	assert!(!stamped, "the store is not stamped fresh");

	Ok(())
}

#[tokio::test]
async fn a_store_without_users_but_with_state_migrates() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		legacy_fresh(services).await?;
		seed_rooms(services)?;

		return db.engine.sync();
	}

	migrations(services).await?;

	assert!(stamped(db, MARKER).await?, "the step ran");

	assert_reads_as_blobs(services).await
}

#[tokio::test]
async fn a_fresh_store_is_stamped_without_building() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	let stamped_fresh = caught(migrations(services)).await;

	assert_eq!(stamped_fresh, Ok(()), "a store holding nothing starts");
	assert_eq!(services.globals.db.database_version().await, u64::MAX, "the version is stamped");

	let marker = db["stepid_marker"].get(MARKER.name).await.ok();

	assert_eq!(
		marker.as_deref(),
		Some(&[4][..]),
		"the marker is stamped in the namespace, with its class"
	);

	for map in STATE_MAPS {
		assert!(db[map].is_empty().await?, "{map} holds nothing");
	}

	Ok(())
}
