#![cfg(test)]

use std::{future::ready, path::Path, sync::Arc};

use rust_rocksdb::{BoundColumnFamily, DB, Error as EngineError, IteratorMode, Options};
use tuwunel::Args;
use tuwunel_core::{
	Error, Result, err,
	result::NotFound,
	ruma::{RoomId, UserId},
	utils::BoolExt,
};
use tuwunel_database::Deserialized;
use tuwunel_service::{Services, users::PASSWORD_SENTINEL};

use self::{
	fixture::{DatabasePath, boot_at},
	markers::stamped,
	phases::{child_phase, run_phases},
};

#[expect(dead_code)] // Only the readiness probe is used from the client harness.
mod client;
#[expect(dead_code)] // Every phase reopens one database, so only `boot_at` is used.
mod fixture;
mod markers;
#[path = "fixture/phases.rs"]
mod phases;

type Column<'a> = Arc<BoundColumnFamily<'a>>;

const MARKER: &str = "clear_state_local_error_memos";
const UNKNOWN_MARKER: &str = "newer_incompatible";
const OLD_MEMO: &[u8] = b"$old-state-local-memo";
const NEW_MEMO: &[u8] = b"$new-state-local-memo";
const SENTINEL: &[u8] = b"state_local_authoritative_sentinel";
const AUTHORITATIVE_ROOM: &str = "!state-local-migration:tuwunel.invalid";
const AUTHORITATIVE_STATE_HASH: u64 = 0x5A7E_10CA1;
const STATE_MARKER: &str = "migrate_state_manifold";
const REPAIR_RECORD: &str = "repair_short_injectivity_seen";
const LAYOUT: &str = "marker_layout";
const LOST_COLUMN: &str = "shortstatehash_statediff";
const LEGACY_VERSION: u64 = 17;

#[test]
fn migration_gates_hold_across_boots() -> Result {
	if let Some((phase, database)) = child_phase() {
		return match phase.as_str() {
			| "seed" => seed_phase(&database),
			| "migrate" => migrate_phase(&database),
			| "restart" => restart_phase(&database),
			| "reject" => reject_phase(&database),
			| "restore" => restore_phase(&database),
			| "marker-seed" => marker_seed_phase(&database),
			| "marker-writable" => marker_refusal_phase(&database, true),
			| "marker-off" => marker_refusal_phase(&database, false),
			| "lost-seed" => lost_seed_phase(&database),
			| "lost-boot" => lost_boot_phase(&database),
			| "lost-off" => lost_off_phase(&database),
			| _ => panic!("unknown state-local migration phase: {phase}"),
		};
	}

	let database = DatabasePath(Args::test_database_path("state-local-migration"));

	run_phases(&database.0, &["seed", "migrate", "restart", "reject", "restore"])?;

	let marked = DatabasePath(Args::test_database_path("marker-check"));

	run_phases(&marked.0, &["marker-seed"])?;
	plant_unknown_marker(&marked.0)?;
	run_phases(&marked.0, &["marker-writable", "marker-off"])?;

	// Without a pointer only the list taken before the open can name the column.
	let unpointed = lost_column("lost-unpointed")?;

	unpoint(&unpointed.0)?;
	refuse(&unpointed.0, &["lost-boot"])?;

	// The first refused start leaves the column there, empty beside a pointer.
	let pointed = lost_column("lost-column")?;

	refuse(&pointed.0, &["lost-boot", "lost-boot"])?;

	let skipped = lost_column("lost-after-off")?;

	refuse(&skipped.0, &["lost-off", "lost-boot"])
}

fn seed_phase(database: &Path) -> Result {
	boot_at(database, &["fresh"], [], async |services, _| {
		require_stamped(services).await?;
		add_user(services, "migration").await?;

		services.db["eventid_resolvedstate"].insert(OLD_MEMO, b"old");
		services.db["global"].insert(SENTINEL, b"kept");

		let room_id = RoomId::parse(AUTHORITATIVE_ROOM)?;

		services.db["roomid_shortstatehash"]
			.raw_aput::<{ size_of::<u64>() }, _, _>(room_id.as_bytes(), AUTHORITATIVE_STATE_HASH);

		unstamp(services, MARKER);

		Ok(())
	})
}

fn migrate_phase(database: &Path) -> Result {
	boot_at(database, &[], [], async |services, _| {
		require_stamped(services).await?;
		assert!(
			services.db["eventid_resolvedstate"]
				.exists(OLD_MEMO)
				.await
				.is_not_found()
		);

		services.db["global"].exists(SENTINEL).await?;

		assert_authoritative_state(services).await?;

		services.db["eventid_resolvedstate"].insert(NEW_MEMO, b"new");

		Ok(())
	})
}

fn restart_phase(database: &Path) -> Result {
	boot_at(database, &[], ["database_migrations=false"], async |services, _| {
		services.db["eventid_resolvedstate"]
			.exists(NEW_MEMO)
			.await?;

		services.db["global"].exists(SENTINEL).await?;

		assert_authoritative_state(services).await?;

		unstamp(services, MARKER);

		Ok(())
	})
}

fn reject_phase(database: &Path) -> Result {
	let migrations = false;
	let started = start(database, migrations);

	assert!(
		matches!(&started, Err(Error::Config(key, ..)) if *key == "database_migrations"),
		"missing memo-migration marker did not refuse startup: {started:?}",
	);

	Ok(())
}

/// Boots with migrations on or off.
///
/// A server that starts is stopped at once, so a missing refusal fails the test
/// instead of hanging it.
fn start(database: &Path, migrations: bool) -> Result {
	let option = format!("database_migrations={migrations}");

	boot_at(database, &[], [option.as_str()], |_: &Services, _: &str| ready(Ok(())))
}

fn restore_phase(database: &Path) -> Result {
	boot_at(database, &[], [], async |services, _| {
		require_stamped(services).await?;
		assert!(
			services.db["eventid_resolvedstate"]
				.exists(NEW_MEMO)
				.await
				.is_not_found()
		);

		services.db["global"].exists(SENTINEL).await?;

		assert_authoritative_state(services).await?;

		Ok(())
	})
}

/// Seeds the store the refusal boots open, through a fresh boot that adds a user.
///
/// With a user, a boot that got past the marker check would take the migration
/// ladder rather than the fresh path.
fn marker_seed_phase(database: &Path) -> Result {
	boot_at(database, &["fresh"], [], async |services, _| add_user(services, "marker").await)
}

fn marker_refusal_phase(database: &Path, migrations: bool) -> Result {
	let started = start(database, migrations);

	assert!(
		matches!(&started, Err(Error::Database(message)) if message.contains(UNKNOWN_MARKER)),
		"the unknown marker did not refuse startup with migrations={migrations}: {started:?}",
	);

	Ok(())
}

/// Writes what a newer build leaves: the namespaced marker layout, holding a
/// marker this build does not know, of the incompatible class.
///
/// The parent writes it between child boots, after the seeding server has
/// exited, so the next boot meets the marker at startup.
fn plant_unknown_marker(database: &Path) -> Result {
	let db = engine(database)?;
	let [global, markers] = marker_columns(&db)?;

	db.put_cf(&global, LAYOUT, [1])
		.map_err(storage_error)?;

	db.put_cf(&markers, UNKNOWN_MARKER, [4])
		.map_err(storage_error)?;

	synced(&db)
}

fn engine(database: &Path) -> Result<DB> {
	let opts = Options::default();
	let columns = DB::list_cf(&opts, database).map_err(storage_error)?;

	DB::open_cf(&opts, database, &columns).map_err(storage_error)
}

fn synced(db: &DB) -> Result {
	let sync = true;

	db.flush_wal(sync).map_err(storage_error)
}

// The columns of the loose and of the namespaced markers.
fn marker_columns(db: &DB) -> Result<[Column<'_>; 2]> {
	Ok([column(db, "global")?, column(db, "stepid_marker")?])
}

fn column<'a>(db: &'a DB, name: &str) -> Result<Column<'a>> {
	db.cf_handle(name)
		.ok_or_else(|| err!("column {name} missing from the test database"))
}

/// Seeds a database as the release before the state migration left it, without
/// the column of its snapshots.
///
/// That release stamped its markers loose. The memo step's is written back so
/// that a start skipping migrations gets past it to the state migration's check.
fn lost_column(name: &str) -> Result<DatabasePath> {
	let database = DatabasePath(Args::test_database_path(name));

	run_phases(&database.0, &["lost-seed"])?;

	let db = engine(&database.0)?;
	let [global, markers] = marker_columns(&db)?;

	for (map, key) in [(&markers, STATE_MARKER), (&markers, REPAIR_RECORD), (&global, LAYOUT)] {
		db.delete_cf(map, key).map_err(storage_error)?;
	}

	for (key, value) in [(MARKER, &[][..]), ("version", &LEGACY_VERSION.to_be_bytes())] {
		db.put_cf(&global, key, value)
			.map_err(storage_error)?;
	}

	db.drop_cf(LOST_COLUMN).map_err(storage_error)?;
	synced(&db)?;

	Ok(database)
}

/// Seeds what the state migration would have to carry over.
///
/// With a user, a start takes the migrations rather than the fresh path, and
/// with a room's pointer, an empty column reads as a lost one.
fn lost_seed_phase(database: &Path) -> Result {
	boot_at(database, &["fresh"], ["admin.room.create=true"], async |services, _| {
		add_user(services, "lost").await?;

		let pointed = services.db["roomid_shortstatehash"]
			.is_empty()
			.await?
			.is_false();

		assert!(pointed, "the admin room points at its state");

		Ok(())
	})
}

fn unpoint(database: &Path) -> Result {
	let db = engine(database)?;
	let pointers = column(&db, "roomid_shortstatehash")?;

	db.iterator_cf(&pointers, IteratorMode::Start)
		.try_for_each(|row| row.and_then(|(room_id, _)| db.delete_cf(&pointers, room_id)))
		.map_err(storage_error)?;

	synced(&db)
}

/// Runs phases that each expect a refused start.
///
/// What a start left is checked before the next one opens the database, which
/// would otherwise hide a write the next refusal undoes or repeats.
fn refuse(database: &Path, phases: &[&str]) -> Result {
	phases.iter().try_for_each(|phase| {
		run_phases(database, &[phase])?;

		assert_unmigrated(database)
	})
}

fn lost_boot_phase(database: &Path) -> Result {
	let migrations = true;
	let started = start(database, migrations);
	let refused = matches!(
		&started,
		Err(Error::Database(message))
			if message.contains(LOST_COLUMN) && message.contains("the state migration has not run")
	);

	assert!(refused, "the lost column did not refuse startup: {started:?}");

	Ok(())
}

fn lost_off_phase(database: &Path) -> Result {
	let migrations = false;
	let started = start(database, migrations);
	let refused = matches!(
		&started,
		Err(Error::Config("database_migrations", message)) if message.contains("state migration")
	);

	assert!(refused, "the pending state migration did not refuse startup: {started:?}");

	Ok(())
}

/// Asserts that a refused start recorded nothing: the version stays, and neither
/// the repair nor the state migration left its marker.
///
/// Opening the database creates the lost column again, empty, so the next start
/// no longer finds it missing.
fn assert_unmigrated(database: &Path) -> Result {
	let db = engine(database)?;
	let [global, markers] = marker_columns(&db)?;
	let version = db
		.get_cf(&global, "version")
		.map_err(storage_error)?;

	assert_eq!(version.as_deref(), Some(&LEGACY_VERSION.to_be_bytes()[..]), "the version stays");

	for (map, name) in [
		(&global, REPAIR_RECORD),
		(&markers, REPAIR_RECORD),
		(&global, STATE_MARKER),
		(&markers, STATE_MARKER),
	] {
		let stamp = db.get_cf(map, name).map_err(storage_error)?;

		assert_eq!(stamp, None, "{name} is not stamped");
	}

	let row = db
		.iterator_cf(&column(&db, LOST_COLUMN)?, IteratorMode::Start)
		.next();

	assert!(row.is_none(), "the start created the lost column empty");

	Ok(())
}

#[expect(
	clippy::needless_pass_by_value,
	reason = "map_err hands the engine error by value"
)]
fn storage_error(error: EngineError) -> Error { err!("storage engine: {error}") }

async fn add_user(services: &Services, localpart: &str) -> Result {
	let user_id = UserId::parse_with_server_name(localpart, services.globals.server_name())?;

	services
		.users
		.create(&user_id, Some(PASSWORD_SENTINEL), Some("migration test"))
		.await
}

async fn require_stamped(services: &Services) -> Result {
	stamped(services, MARKER)
		.await?
		.then_some(())
		.ok_or_else(|| err!("{MARKER} must be stamped"))
}

fn unstamp(services: &Services, name: &str) {
	for column in ["global", "stepid_marker"] {
		services.db[column].remove(name);
	}
}

async fn assert_authoritative_state(services: &Services) -> Result {
	let room_id = RoomId::parse(AUTHORITATIVE_ROOM)?;
	let shortstatehash: u64 = services.db["roomid_shortstatehash"]
		.get(room_id.as_bytes())
		.await
		.deserialized()?;

	assert_eq!(shortstatehash, AUTHORITATIVE_STATE_HASH);

	Ok(())
}
