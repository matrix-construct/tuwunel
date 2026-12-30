//! Tests the gates a start passes before it migrates: the schema version, the
//! owner, and what counts as a fresh database.
//!
//! A fresh start restamps the version and the owner, and a start that skips
//! migrations returns early, so the version check runs ahead of both. A refusal,
//! and the owner check of a start that skips migrations, write nothing.

use ruma::room_id;
use tuwunel_core::{Result, config::Figment, result::NotFound};

use super::config;
use crate::{
	Services,
	migrations::{
		FOREIGN_LINEAGE_MARKER, SERVER_NAME_KEY, fresh, is_fresh,
		manifold::legacy::encode::{blob, pointer},
		migrations,
	},
	test_utils::{Crash, alice, caught, crash_at_write, fixture, phased_fixture, refuses},
};

// A schema version this build does not know.
const NEWER: u64 = 18;

// The version the conduwuit lineage records above ours.
const FOREIGN: u64 = 22;

const OTHER: &str = "other.example";

#[tokio::test]
async fn a_newer_database_without_users_is_refused() -> Result {
	assert_newer_is_refused(config()).await
}

async fn assert_newer_is_refused(config: Figment) -> Result {
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let globals = &services.globals.db;

	fresh(services).await?;
	globals.bump_database_version(NEWER);

	let refused = caught(migrations(services)).await;

	assert!(refuses(&refused, "version 18 is newer"), "a newer database: {refused:?}");
	assert_eq!(globals.database_version().await, NEWER, "the version stays");

	Ok(())
}

#[tokio::test]
async fn a_start_skipping_migrations_refuses_a_newer_database() -> Result {
	assert_newer_is_refused(skipping()).await
}

fn skipping() -> Figment { config().merge(("database_migrations", false)) }

#[tokio::test]
async fn an_undecodable_version_refuses_ahead_of_the_fresh_test() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	fresh(services).await?;

	// Too short to read, then one byte past a version.
	for record in [&[1; 3][..], &[0; 9]] {
		global.insert(b"version", record);

		let refused = caught(migrations(services)).await;

		assert!(refuses(&refused, "version does not decode"), "{record:?}: {refused:?}");
		assert_eq!(&*global.get(b"version").await?, record, "the record is kept");
	}

	Ok(())
}

#[tokio::test]
async fn a_start_skipping_migrations_checks_the_owner_without_writing() -> Result {
	let Some(fixture) = fixture(skipping()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	fresh(services).await?;
	global.insert(SERVER_NAME_KEY, OTHER);

	let owned = caught(migrations(services)).await;

	assert!(refuses(&owned, OTHER), "another server's database: {owned:?}");

	global.insert(SERVER_NAME_KEY, [0x80_u8]);

	let undecodable = caught(migrations(services)).await;

	assert!(undecodable.is_err(), "an undecodable stamp refuses");
	assert_eq!(&*global.get(SERVER_NAME_KEY).await?, [0x80_u8], "and is kept");

	// A local user would let the backfill stamp this server's name.
	global.remove(SERVER_NAME_KEY);
	services.users.create(alice(), None, None).await?;

	let unstamped = caught(migrations(services)).await;

	assert_eq!(unstamped, Ok(()), "an unstamped database passes");
	assert!(global.get(SERVER_NAME_KEY).await.is_missing(), "and stays unstamped");

	// Foreign by its lineage key alone, at a version above this build's.
	global.insert(SERVER_NAME_KEY, "localhost");
	global.insert(FOREIGN_LINEAGE_MARKER, b"");
	services.globals.db.bump_database_version(FOREIGN);

	let foreign = caught(migrations(services)).await;

	assert_eq!(foreign, Ok(()), "a foreign database's own version passes");

	Ok(())
}

#[tokio::test]
async fn a_foreign_import_ended_at_its_name_stamp_boots_again() -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let global = &db["global"];
	let globals = &services.globals.db;

	match phase {
		// Local users, no name stamp and no lineage key, as Conduit leaves a database.
		| 0 => {
			fresh(services).await?;
			global.remove(SERVER_NAME_KEY);
			globals.bump_database_version(NEWER);
			services.users.create(alice(), None, None).await?;

			db.engine.sync()
		},
		| 1 => {
			let rows = [("global", SERVER_NAME_KEY)];

			crash_at_write(services, &rows, Crash::After, migrations(services)).await
		},
		| _ => {
			let named = global.get(SERVER_NAME_KEY).await?;

			assert_eq!(&*named, b"localhost", "the ended start stamped the name");
			assert_eq!(globals.database_version().await, 17, "and had claimed the version");

			assert_imports(services, "the next start").await;

			// Another server's release ran it again, so its key and version are back.
			global.insert(FOREIGN_LINEAGE_MARKER, b"");
			globals.bump_database_version(FOREIGN);

			assert_imports(services, "a start on a foreign database named before").await;

			Ok(())
		},
	}
}

async fn assert_imports(services: &Services, start: &str) {
	let imported = caught(migrations(services)).await;
	let version = services.globals.db.database_version().await;

	assert_eq!(imported, Ok(()), "{start} imports the database");
	assert_eq!(version, 17, "{start} leaves this build's version");
}

#[tokio::test]
async fn fresh_needs_no_users_state_or_other_owner() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let global = &db["global"];
	let room_id = room_id!("!room:localhost");

	assert!(is_fresh(services).await?, "a database holding nothing");

	global.insert(SERVER_NAME_KEY, "localhost");

	assert!(is_fresh(services).await?, "this server's stamp");

	global.insert(SERVER_NAME_KEY, OTHER);

	assert!(!is_fresh(services).await?, "another server's stamp");

	global.insert(SERVER_NAME_KEY, [0x80_u8]);

	assert!(is_fresh(services).await.is_err(), "an undecodable stamp is no answer");

	global.insert(SERVER_NAME_KEY, "localhost");
	pointer(db, room_id, 1);

	assert!(!is_fresh(services).await?, "a room pointer");

	db["roomid_shortstatehash"].remove(room_id);
	blob(db, 1, None, &[(1, 1)].into(), &[].into());

	assert!(!is_fresh(services).await?, "a legacy snapshot");

	db["shortstatehash_statediff"].remove(&1_u64.to_be_bytes());

	assert!(is_fresh(services).await?, "the state is gone again");

	services.users.create(alice(), None, None).await?;

	assert!(!is_fresh(services).await?, "a user");

	Ok(())
}
