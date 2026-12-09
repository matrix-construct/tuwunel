#![cfg(test)]

use std::{
	env::{current_exe, var},
	fs::remove_dir_all,
	future::ready,
	path::{Path, PathBuf},
	process::Command,
};

use rust_rocksdb::{DB, Error as EngineError, Options};
use tuwunel::{Args, Runtime, Server, async_exec, async_run, async_start, async_stop};
use tuwunel_core::{
	Error, Result, err,
	result::NotFound,
	ruma::{RoomId, UserId},
};
use tuwunel_database::Deserialized;
use tuwunel_service::{Services, users::PASSWORD_SENTINEL};

use self::markers::stamped;

mod markers;

const CHILD_DATABASE_ENV: &str = "STATE_LOCAL_MIGRATION_TEST_DATABASE";
const CHILD_PHASE_ENV: &str = "STATE_LOCAL_MIGRATION_TEST_PHASE";
const MARKER: &str = "clear_state_local_error_memos";
const UNKNOWN_MARKER: &str = "newer_incompatible";
const OLD_MEMO: &[u8] = b"$old-state-local-memo";
const NEW_MEMO: &[u8] = b"$new-state-local-memo";
const SENTINEL: &[u8] = b"state_local_authoritative_sentinel";
const AUTHORITATIVE_ROOM: &str = "!state-local-migration:tuwunel.invalid";
const AUTHORITATIVE_STATE_HASH: u64 = 0x5A7E_10CA1;

struct DatabasePath(PathBuf);

impl Drop for DatabasePath {
	fn drop(&mut self) { remove_dir_all(&self.0).ok(); }
}

#[test]
fn migration_gates_hold_across_boots() -> Result {
	if let Ok(phase) = var(CHILD_PHASE_ENV) {
		let database = PathBuf::from(
			var(CHILD_DATABASE_ENV).expect("migration child database is configured"),
		);

		return match phase.as_str() {
			| "seed" => seed_phase(&database),
			| "migrate" => migrate_phase(&database),
			| "restart" => restart_phase(&database),
			| "reject" => reject_phase(&database),
			| "restore" => restore_phase(&database),
			| "marker-seed" => marker_seed_phase(&database),
			| "marker-writable" => marker_refusal_phase(&database, true),
			| "marker-off" => marker_refusal_phase(&database, false),
			| _ => panic!("unknown state-local migration phase: {phase}"),
		};
	}

	let database = DatabasePath(Args::test_database_path("state-local-migration"));

	for phase in ["seed", "migrate", "restart", "reject", "restore"] {
		run_child(&database.0, phase)?;
	}

	let marked = DatabasePath(Args::test_database_path("marker-check"));

	run_child(&marked.0, "marker-seed")?;
	plant_unknown_marker(&marked.0)?;

	for phase in ["marker-writable", "marker-off"] {
		run_child(&marked.0, phase)?;
	}

	Ok(())
}

fn run_child(database: &Path, phase: &str) -> Result {
	let output = Command::new(current_exe()?)
		.env(CHILD_DATABASE_ENV, database)
		.env(CHILD_PHASE_ENV, phase)
		.output()?;

	assert!(
		output.status.success(),
		"state-local migration {phase} child failed with {}\nstdout:\n{}\nstderr:\n{}",
		output.status,
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr),
	);

	Ok(())
}

fn seed_phase(database: &Path) -> Result {
	let args = Args::default_test(&["fresh"]).with_database_path(database);

	with_started_server(&args, async |services| {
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
	let args = Args::default_test(&[]).with_database_path(database);

	with_started_server(&args, async |services| {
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
	let args = Args::default_test(&[])
		.with_database_path(database)
		.with_option("database_migrations=false");

	with_started_server(&args, async |services| {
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
	let args = Args::default_test(&[])
		.with_database_path(database)
		.with_option("database_migrations=false");

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async_exec(&server));

	drop(runtime);

	assert!(
		matches!(result, Err(Error::Config(key, ..)) if key == "database_migrations"),
		"missing memo-migration marker did not refuse startup: {result:?}",
	);

	Ok(())
}

fn restore_phase(database: &Path) -> Result {
	let args = Args::default_test(&[]).with_database_path(database);

	with_started_server(&args, async |services| {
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
	let args = Args::default_test(&["fresh"]).with_database_path(database);

	with_started_server(&args, async |services| add_user(services, "marker").await)
}

fn marker_refusal_phase(database: &Path, migrations: bool) -> Result {
	let args = Args::default_test(&[])
		.with_database_path(database)
		.with_option(format!("database_migrations={migrations}"));

	let started = with_started_server(&args, |_: &Services| ready(Ok(())));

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
	let opts = Options::default();
	let columns = DB::list_cf(&opts, database).map_err(storage_error)?;
	let db = DB::open_cf(&opts, database, &columns).map_err(storage_error)?;
	let column = |name| {
		db.cf_handle(name)
			.ok_or_else(|| err!("column {name} missing from the test database"))
	};

	db.put_cf(&column("global")?, b"marker_layout", [1])
		.map_err(storage_error)?;

	db.put_cf(&column("stepid_marker")?, UNKNOWN_MARKER, [4])
		.map_err(storage_error)?;

	db.flush_wal(true).map_err(storage_error)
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

fn with_started_server<F>(args: &Args, inspect: F) -> Result
where
	F: AsyncFnOnce(&Services) -> Result,
{
	let runtime = Runtime::new(Some(args))?;
	let server = Server::new(Some(args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let outcome = inspect(&services).await;
		let shutdown = server.server.shutdown();

		drop(services);

		let run = async_run(&server).await;
		let stop = async_stop(&server).await;

		outcome.and(shutdown).and(run).and(stop)
	});

	drop(runtime);

	result
}
