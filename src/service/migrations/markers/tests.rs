use std::{panic::AssertUnwindSafe, sync::Arc};

use futures::FutureExt;
use tuwunel_core::{Error, Result, config::Figment, itertools::Itertools, result::NotFound};
use tuwunel_database::{Database, Map};

use super::{
	COLUMN, COMPATIBLE, Class, LAYOUT, LAYOUT_VERSION, Marker, REGISTRY, Storage, present,
	remove, stamp, storage,
};
use crate::{
	migrations::{
		CLEAR_STATE_LOCAL_ERROR_MEMOS, FIX_PDU_MISSING_ROOM_ID, MARKERS, RERUNS,
		Rerun::{Clear, Refuse},
		SPLIT_CONDUIT_HIGHLIGHT, migrations,
	},
	test_utils::fixture,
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

async fn left_after_remove(db: &Database) -> Result<[Row; 2]> {
	let (global, column) = (&db["global"], &db[COLUMN]);
	let marker = FIX_PDU_MISSING_ROOM_ID;

	global.insert(marker.name, []);
	column.insert(marker.name, [1]);
	remove(db, marker)?;

	Ok([row(global, marker).await?, row(column, marker).await?])
}

async fn row(map: &Arc<Map>, marker: &Marker) -> Result<Row> {
	map.get(marker.name)
		.map(|read| read.present().map(|value| value.map(Vec::from)))
		.await
}
