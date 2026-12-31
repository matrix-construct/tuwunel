//! Tests the gates a start passes before it migrates: the schema version, the
//! owner, and what counts as a fresh database.
//!
//! A refusal by one of these gates, and the owner check of a start that skips
//! migrations, write nothing.

use ruma::room_id;
use tuwunel_core::{Result, result::NotFound};

use super::{config, skipping};
use crate::{
	migrations::{
		SERVER_NAME_KEY, fresh, is_fresh, legacy_fresh,
		manifold::{
			MARKER as STATE_MARKER,
			legacy::encode::{blob, pointer},
		},
		marker_present, migrations,
	},
	test_utils::{Crash, alice, caught, crash_at_write, fixture, phased_fixture, refuses},
};

// The version another server records above the one our releases did.
const FOREIGN: u64 = 18;

const OTHER: &str = "other.example";

#[tokio::test]
async fn an_undecodable_version_refuses_a_database_with_users() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];

	fresh(services).await?;
	services.users.create(alice(), None, None).await?;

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
			legacy_fresh(services).await?;
			global.remove(SERVER_NAME_KEY);
			globals.bump_database_version(FOREIGN);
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
			assert_eq!(globals.database_version().await, FOREIGN, "and no version of ours");

			let imported = caught(migrations(services)).await;

			assert_eq!(imported, Ok(()), "the next start imports the database");
			assert_eq!(globals.database_version().await, u64::MAX, "and records our version");
			assert!(marker_present(services, STATE_MARKER).await?, "its state migrated");

			Ok(())
		},
	}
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
