use std::{panic::AssertUnwindSafe, sync::Arc};

use futures::FutureExt;
use tuwunel_core::{
	Error, Result, Server, config::Figment, itertools::Itertools, result::NotFound,
};
use tuwunel_database::{Database, Map};

use super::{
	COLUMN, COMPATIBLE, Class, LAYOUT, LAYOUT_VERSION, Marker, REGISTRY, Storage, check_unknown,
	present, remove, stamp, storage,
};
use crate::{
	migrations::{
		CLEAR_STATE_LOCAL_ERROR_MEMOS, FIX_PDU_MISSING_ROOM_ID, MARKERS, RERUNS,
		Rerun::{Clear, Refuse},
		SPLIT_CONDUIT_HIGHLIGHT, migrations,
	},
	test_utils::{Warnings, fixture, open_server},
};

type Row = Option<Vec<u8>>;

type Planted<'a> = (&'a str, &'a [u8]);

#[test]
fn class_bytes_are_pinned() {
	let pinned = [
		(COMPATIBLE, 1),
		(Class::Compatible { reap: true }, 2),
		(Class::ReadOnly, 3),
		(Class::Incompatible, 4),
	];

	for (class, byte) in pinned {
		assert_eq!(u8::from(class), byte, "{class:?} encodes as {byte}");
		assert_eq!(Class::try_from(byte), Ok(class), "{byte} decodes as {class:?}");
	}
}

#[test]
fn unknown_class_bytes_refuse() {
	for byte in [0, 5, 9, 255] {
		assert_eq!(Class::try_from(byte), Err(byte), "{byte} is no class");
	}
}

#[test]
fn marker_displays_its_name() {
	let marker = Marker::new("x_step", COMPATIBLE);

	assert_eq!(marker.to_string(), "x_step");
	assert_eq!(marker.name, "x_step");
	assert_eq!(marker.class, COMPATIBLE);
}

#[test]
fn registry_covers_markers_and_reruns() {
	let unique = REGISTRY
		.iter()
		.map(|marker| marker.name)
		.all_unique();

	assert!(unique, "a registered name is listed twice");

	let cleared = RERUNS.iter().flat_map(|&(_, rerun)| match rerun {
		| Clear(markers) => markers,
		| Refuse(_) => &[],
	});

	for marker in MARKERS.iter().chain(cleared) {
		assert!(REGISTRY.contains(marker), "{marker} is not registered");
	}
}

#[tokio::test]
async fn stamp_and_present_follow_the_switch() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let (global, column) = (&db["global"], &db[COLUMN]);

	stamp(db, FIX_PDU_MISSING_ROOM_ID).await?;

	assert_eq!(row(global, FIX_PDU_MISSING_ROOM_ID).await?, Some(vec![]));
	assert_eq!(row(column, FIX_PDU_MISSING_ROOM_ID).await?, None);
	assert!(present(db, FIX_PDU_MISSING_ROOM_ID).await?);

	namespace(db);

	assert!(
		!present(db, FIX_PDU_MISSING_ROOM_ID).await?,
		"the loose key still reads once namespaced"
	);

	stamp(db, SPLIT_CONDUIT_HIGHLIGHT).await?;

	assert_eq!(row(column, SPLIT_CONDUIT_HIGHLIGHT).await?, Some(vec![1]));
	assert_eq!(row(global, SPLIT_CONDUIT_HIGHLIGHT).await?, None);
	assert!(present(db, SPLIT_CONDUIT_HIGHLIGHT).await?);

	Ok(())
}

#[tokio::test]
async fn layout_byte_selects_the_storage() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let global = &db["global"];

	assert_eq!(storage(db).await?, Storage::Loose);

	namespace(db);

	assert_eq!(storage(db).await?, Storage::Namespace);

	let unknown: [&[u8]; 2] = [&[2], &[]];

	for layout in unknown {
		global.insert(LAYOUT, layout);

		let error = storage(db)
			.await
			.expect_err("an unknown layout refuses");

		let named = format!("layout {layout:?}");

		assert!(error.to_string().contains(&named), "{error} does not name {named}");
	}

	Ok(())
}

#[tokio::test]
async fn remove_clears_both_storages() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;

	assert_eq!(left_after_remove(db).await?, [None, None], "without the switch");

	namespace(db);

	assert_eq!(left_after_remove(db).await?, [None, None], "with the switch");

	Ok(())
}

#[tokio::test]
async fn unregistered_stamp_panics_and_writes_nothing() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let (global, column) = (&db["global"], &db[COLUMN]);
	let unregistered = Marker::new("unregistered_step", COMPATIBLE);
	let reclassed = Marker::new(SPLIT_CONDUIT_HIGHLIGHT.name, Class::Incompatible);

	for marker in [&unregistered, &reclassed] {
		let stamped = AssertUnwindSafe(stamp(db, marker))
			.catch_unwind()
			.await;

		assert!(stamped.is_err(), "stamping {marker} did not panic");
		assert_eq!(row(global, marker).await?, None, "{marker} stamped loose");
		assert_eq!(row(column, marker).await?, None, "{marker} stamped namespaced");
	}

	Ok(())
}

#[tokio::test]
async fn check_precedes_the_migrations_off_return() -> Result {
	let config = config().merge(("database_migrations", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	// The memo the migrations-off return requires, and a marker from a newer build.
	namespaced(&services.db, &[
		(CLEAR_STATE_LOCAL_ERROR_MEMOS.name, &[1]),
		("newer_incompatible", &[4]),
	]);

	let refused = migrations(services).await;

	assert!(names(&refused, "newer_incompatible"), "not refused first: {refused:?}");

	Ok(())
}

#[tokio::test]
async fn unknown_incompatible_refuses_and_changes_nothing() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (db, server) = (&fixture.services.db, &fixture.services.server);

	namespaced(db, &[("newer_incompatible", &[4])]);

	let refusal = check_refusal(db).await;

	assert!(refusal.contains("newer_incompatible (incompatible)"), "{refusal}");
	assert_eq!(named_row(&db[COLUMN], "newer_incompatible").await?, Some(vec![4]));

	for mode in ["rocksdb.read_only", "rocksdb.secondary"] {
		let reopened = reopened(server, mode).await?;
		let refusal = check_refusal(&reopened).await;

		assert!(refusal.contains("newer_incompatible (incompatible)"), "{mode}: {refusal}");
	}

	Ok(())
}

#[tokio::test]
async fn unknown_read_only_compatible_refuses_only_writable() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (db, server) = (&fixture.services.db, &fixture.services.server);

	namespaced(db, &[("newer_read_only", &[3])]);

	let refusal = check_refusal(db).await;

	assert!(refusal.contains("newer_read_only (read-only compatible)"), "{refusal}");
	assert!(refusal.contains("rocksdb.read_only"), "no read-only hint: {refusal}");

	for mode in ["rocksdb.read_only", "rocksdb.secondary"] {
		let reopened = reopened(server, mode).await?;

		assert_passes(&reopened, mode).await;
	}

	db[COLUMN].insert("newer_incompatible", [4]);

	let refusal = check_refusal(db).await;

	assert!(!refusal.contains("rocksdb.read_only"), "hint beside an incompatible: {refusal}");

	Ok(())
}

#[tokio::test]
async fn unknown_compatible_passes_and_stays() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;

	namespaced(db, &[("newer_compatible", &[1])]);

	assert_passes(db, "a compatible marker").await;
	assert_eq!(named_row(&db[COLUMN], "newer_compatible").await?, Some(vec![1]));

	Ok(())
}

#[tokio::test]
async fn unknown_reaped_goes_only_on_a_writable_engine() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (db, server) = (&fixture.services.db, &fixture.services.server);
	let column = &db[COLUMN];

	namespaced(db, &[("newer_reaped", &[2])]);

	let read_only = reopened(server, "rocksdb.read_only").await?;

	assert_passes(&read_only, "a read-only open").await;
	assert_eq!(named_row(column, "newer_reaped").await?, Some(vec![2]), "reaped read-only");

	assert_passes(db, "a writable open").await;
	assert_eq!(named_row(column, "newer_reaped").await?, None, "kept on a writable open");

	Ok(())
}

#[tokio::test]
async fn an_empty_reaped_name_is_still_logged() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;

	namespaced(db, &[("", &[2])]);

	let warnings = Warnings::capture();

	assert_passes(db, "an empty reaped name").await;
	assert!(warnings.warned("markers", "\"\""), "the reap was not logged by name");
	assert_eq!(named_row(&db[COLUMN], "").await?, None, "kept on a writable open");

	Ok(())
}

#[tokio::test]
async fn refusal_keeps_a_reaped_marker() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let column = &db[COLUMN];

	// The reaped row sorts first, so the scan stages its delete before it meets the refusal.
	namespaced(db, &[("newer_cache_reaped", &[2]), ("newer_incompatible", &[4])]);

	let refusal = check_refusal(db).await;

	assert!(refusal.contains("newer_incompatible (incompatible)"), "{refusal}");
	assert_eq!(
		named_row(column, "newer_cache_reaped").await?,
		Some(vec![2]),
		"reaped on a refusal"
	);

	Ok(())
}

#[tokio::test]
async fn registered_name_passes_whatever_its_class() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;

	namespaced(db, &[(FIX_PDU_MISSING_ROOM_ID.name, &[4])]);

	assert_passes(db, "a registered marker stored incompatible").await;

	Ok(())
}

#[tokio::test]
async fn planted_row_without_the_switch_is_inert() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let column = &db[COLUMN];

	column.insert("newer_incompatible", [4]);

	assert_passes(db, "a loose store").await;
	assert_eq!(named_row(column, "newer_incompatible").await?, Some(vec![4]));

	Ok(())
}

#[tokio::test]
async fn undecodable_classes_refuse() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let rows: [Planted<'_>; 3] =
		[("class_zero", &[0]), ("class_nine", &[9]), ("class_empty", &[])];

	namespaced(db, &rows);

	let refusal = check_refusal(db).await;

	for (name, _) in rows {
		let named = format!("{name} (unreadable class)");

		assert!(refusal.contains(&named), "{refusal} does not name {named}");
	}

	Ok(())
}

#[tokio::test]
async fn unknown_layout_refuses() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;

	assert_passes(db, "a store without the switch").await;

	db["global"].insert(LAYOUT, [2]);

	let refusal = check_refusal(db).await;

	assert!(refusal.contains("layout [2]"), "{refusal}");

	Ok(())
}

#[tokio::test]
async fn check_precedes_the_fresh_test() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	assert_eq!(services.users.count().await, 0, "the fresh test needs a store without users");

	namespaced(&services.db, &[("newer_incompatible", &[4])]);

	let refused = migrations(services).await;
	let globals = &services.globals.db;
	let version = globals.database_version_record().await;

	assert!(names(&refused, "newer_incompatible"), "not refused first: {refused:?}");
	assert!(version.is_not_found(), "the fresh path stamped the version");

	Ok(())
}

#[tokio::test]
async fn compatible_unknowns_pass_the_production_entry() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (services, db) = (&fixture.services, &fixture.services.db);
	let column = &db[COLUMN];

	namespaced(db, &[("newer_compatible", &[1]), ("newer_reaped", &[2])]);

	migrations(services).await?;

	assert_eq!(named_row(column, "newer_compatible").await?, Some(vec![1]));
	assert_eq!(named_row(column, "newer_reaped").await?, None, "kept through migrations()");

	Ok(())
}

fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }

fn namespace(db: &Database) { db["global"].insert(LAYOUT, [LAYOUT_VERSION]); }

fn namespaced(db: &Database, rows: &[Planted<'_>]) {
	namespace(db);

	for &(name, value) in rows {
		db[COLUMN].insert(name, value);
	}
}

fn names(result: &Result, name: &str) -> bool {
	matches!(result, Err(Error::Database(message)) if message.contains(name))
}

async fn check_refusal(db: &Database) -> String {
	check_unknown(db)
		.map(|checked| {
			checked
				.expect_err("the marker check refuses")
				.to_string()
		})
		.await
}

async fn reopened(server: &Server, mode: &str) -> Result<Arc<Database>> {
	let server = open_server(server, mode)?;

	Database::open(&server).await
}

async fn assert_passes(db: &Database, case: &str) {
	let checked = check_unknown(db).await;

	assert!(checked.is_ok(), "{case} refused: {checked:?}");
}

async fn left_after_remove(db: &Database) -> Result<[Row; 2]> {
	let (global, column) = (&db["global"], &db[COLUMN]);
	let marker = FIX_PDU_MISSING_ROOM_ID;

	global.insert(marker.name, []);
	column.insert(marker.name, [1]);
	remove(db, marker)?;

	Ok([row(global, marker).await?, row(column, marker).await?])
}

async fn row(map: &Arc<Map>, marker: &Marker) -> Result<Row> { named_row(map, marker.name).await }

async fn named_row(map: &Arc<Map>, name: &str) -> Result<Row> {
	map.get(name)
		.map(|read| read.present().map(|value| value.map(Vec::from)))
		.await
}
