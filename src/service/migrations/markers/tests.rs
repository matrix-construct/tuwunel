use std::{collections::BTreeMap, panic::AssertUnwindSafe, sync::Arc};

use futures::{FutureExt, TryStreamExt};
use tuwunel_core::{
	Error, Result, Server, config::Figment, itertools::Itertools, result::NotFound,
};
use tuwunel_database::{Database, Map};

use super::{
	COLUMN, COMPATIBLE, Class, LAYOUT, LAYOUT_VERSION, LOOSE, Marker, REGISTRY, Storage,
	check_unknown, foreign_present, present, remove, stage_fresh, stamp, storage, translate,
};
use crate::{
	migrations::{
		CLEAR_STATE_LOCAL_ERROR_MEMOS, FIX_PDU_MISSING_ROOM_ID, MARKERS,
		REBUILD_THREAD_SUMMARIES, RERUNS,
		Rerun::{Clear, Refuse},
		SPLIT_CONDUIT_HIGHLIGHT, fresh, migrate, migrations,
	},
	test_utils::{Warnings, fixture, open_server},
};

type Row = Option<Vec<u8>>;

type Planted<'a> = (&'a str, &'a [u8]);

type Rows = BTreeMap<String, Vec<u8>>;

/// Lists the `global` keys a store keeps beside its markers.
///
/// They are store state rather than markers, so they stay in `global` once the
/// layout switches to the namespace.
const STORE_KEYS: [&str; 6] = [
	"c",
	"keypair",
	"version",
	"server_name",
	"server_user_localpart",
	"vapid_secret_key",
];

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

#[tokio::test]
async fn translate_moves_a_tuwunel_store() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (services, db) = (&fixture.services, &fixture.services.db);
	let global = &db["global"];

	fresh(services).await?;

	// Three steps a fresh store does not stamp, and a declined repair's record.
	global.insert("split_conduit_highlight", []);
	global.insert("imported_conduit_knocks", []);
	global.insert("imported_conduit_profiles", []);
	global.insert("fix_short_injectivity", b"declined");

	// An unfinished step leaves its marker absent.
	remove(db, REBUILD_THREAD_SUMMARIES)?;

	let markers = marker_rows(db).await?;

	translate(db, db.txn()).await?.try_execute()?;

	let expected: Rows = markers
		.into_iter()
		.map(|(name, payload)| (name, classed(&payload)))
		.collect();

	assert_eq!(rows(&db[COLUMN]).await?, expected);
	assert_eq!(row(&db[COLUMN], REBUILD_THREAD_SUMMARIES).await?, None);
	assert_eq!(marker_rows(db).await?, Rows::new(), "markers left loose");
	assert_eq!(named_row(global, "marker_layout").await?, Some(vec![LAYOUT_VERSION]));

	Ok(())
}

#[tokio::test]
async fn translate_leaves_foreign_and_store_keys() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let (until, continuwuity_version) = (7_u64.to_be_bytes(), 22_u64.to_be_bytes());
	let (counter, conduit_version) = (9_u64.to_be_bytes(), 18_u64.to_be_bytes());

	assert_translates(
		db,
		&[
			("feat_sha256_media", &[]),
			("fix_bad_double_separator_in_state_cache", &[]),
			("retroactively_fix_bad_data_from_roomuserid_joined", &[]),
			("fix_referencedevents_missing_sep", &[]),
			("fix_readreceiptid_readreceipt_duplicates", &[]),
			("populate_userroomid_leftstate_table", &[]),
			("unembed_unsigned_info", &[]),
			("fix_corrupt_msc4133_fields", &[]),
			("populate_roomts_pduid_until", &until),
			("version", &continuwuity_version),
		],
		&[
			"feat_sha256_media",
			"fix_bad_double_separator_in_state_cache",
			"retroactively_fix_bad_data_from_roomuserid_joined",
			"fix_referencedevents_missing_sep",
			"fix_readreceiptid_readreceipt_duplicates",
		],
	)
	.await?;

	assert_translates(
		db,
		&[
			("feat_sha256_media", &[]),
			("fix_pdu_missing_room_id", &[]),
			("repair_short_injectivity_seen", br#"{"version":1}"#),
			("version", &conduit_version),
			("c", &counter),
			("keypair", b"conduit keypair"),
		],
		&["feat_sha256_media", "fix_pdu_missing_room_id", "repair_short_injectivity_seen"],
	)
	.await
}

#[tokio::test]
async fn translate_covers_every_marker_the_ladder_stamps() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let (services, db) = (&fixture.services, &fixture.services.db);

	fresh(services).await?;
	migrate(services, false).await?;
	translate(db, db.txn()).await?.try_execute()?;

	assert_eq!(marker_rows(db).await?, Rows::new(), "markers left loose");

	Ok(())
}

#[tokio::test]
async fn stage_fresh_namespaces_a_zero_user_store() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let global = &db["global"];

	// Loose markers an older build left on a store without users.
	global.insert("fix_pdu_missing_room_id", []);
	global.insert("rebuild_thread_activity", []);

	stage_fresh(db, db.txn()).try_execute()?;

	let expected: Rows = MARKERS
		.into_iter()
		.map(|marker| (marker.name.to_owned(), vec![u8::from(marker.class)]))
		.collect();

	assert_eq!(rows(&db[COLUMN]).await?, expected);
	assert_eq!(marker_rows(db).await?, Rows::new(), "markers left loose");
	assert_eq!(named_row(global, "marker_layout").await?, Some(vec![LAYOUT_VERSION]));

	Ok(())
}

#[test]
fn loose_table_is_pinned() {
	let pinned = [
		"feat_sha256_media",
		"fix_pdu_missing_room_id",
		"fix_bad_double_separator_in_state_cache",
		"retroactively_fix_bad_data_from_roomuserid_joined",
		"fix_referencedevents_missing_sep",
		"fix_readreceiptid_readreceipt_duplicates",
		"fix_hashed_sentinel_passwords",
		"upgrade_legacy_mediaid_user",
		"remove_remote_media_userid",
		"rebuild_roomid_tscount_pducount",
		"rebuild_relatesto_typed",
		"migrate_profile_keys_to_useridprofilekey",
		"rebuild_thread_summaries",
		"clear_servername_status",
		"clear_state_local_error_memos",
		"adopt_foreign_account_status",
		"adopt_foreign_email_bindings",
		"restore_foreign_token_expiry",
		"adopt_foreign_token_expiry",
		"restore_foreign_redactions",
		"rebuild_live_thread_activity",
		"split_conduit_highlight",
		"imported_conduit_knocks",
		"repair_short_injectivity_seen",
		"fix_short_injectivity",
		"clear_auth_chain_cache",
		"rebuild_thread_activity",
		"adopt_foreign_moderation",
		"rekey_threaded_receipts",
		"remove_backfilled_private_reads",
		"restore_foreign_prev_content",
		"imported_conduit_profiles",
		"seed_pushkeysender_pusher",
	];

	assert_eq!(LOOSE.map(|marker| marker.name), pinned);

	for marker in LOOSE {
		assert_eq!(marker.class, COMPATIBLE, "{marker} is not compatible");
		assert!(REGISTRY.contains(&marker), "{marker} is not registered");
	}
}

#[tokio::test]
async fn foreign_present_reads_global_in_both_regimes() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let lineage = b"populate_userroomid_leftstate_table";

	db["global"].insert("unembed_unsigned_info", []);
	db[COLUMN].insert(lineage, [1]);

	assert!(foreign_present(db, b"unembed_unsigned_info").await?, "absent while loose");

	namespace(db);

	assert!(foreign_present(db, b"unembed_unsigned_info").await?, "absent once namespaced");
	assert!(!foreign_present(db, lineage).await?, "a namespaced row reads as foreign");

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

/// Reads the `global` rows a namespaced store no longer holds.
///
/// Every row but store state and the layout switch is a marker, whatever its
/// name, so a marker the table misses still shows here.
async fn marker_rows(db: &Database) -> Result<Rows> {
	let global = rows(&db["global"]).await?;
	let markers = global
		.into_iter()
		.filter(|(name, _)| !STORE_KEYS.contains(&name.as_str()) && name.as_bytes().ne(LAYOUT))
		.collect();

	Ok(markers)
}

async fn rows(map: &Arc<Map>) -> Result<Rows> {
	map.raw_stream()
		.map_ok(|(key, value)| (String::from_utf8_lossy(key).into_owned(), value.to_vec()))
		.try_collect()
		.await
}

/// Plants a store's shape loose on an empty namespace, translates it, and checks
/// every `global` row.
///
/// A row named in `moved` must reach `stepid_marker` behind the compatible class
/// byte and leave `global`; every other row must stay in `global` byte for byte
/// and stay out of `stepid_marker`.
async fn assert_translates(db: &Database, shape: &[Planted<'_>], moved: &[&str]) -> Result {
	let (global, column) = (&db["global"], &db[COLUMN]);

	// A store reaches the translation without the switch or a namespace.
	global.remove(LAYOUT);

	for name in rows(column).await?.into_keys() {
		column.remove(&name);
	}

	for &(name, value) in shape {
		global.insert(name, value);
	}

	let before = rows(global).await?;

	translate(db, db.txn()).await?.try_execute()?;

	let (after, stamps) = (rows(global).await?, rows(column).await?);

	for (name, value) in &before {
		let (loose, namespaced) = (after.get(name), stamps.get(name));

		if moved.contains(&name.as_str()) {
			assert_eq!(loose, None, "{name} left loose");
			assert_eq!(namespaced, Some(&classed(value)), "{name} not moved");
		} else {
			assert_eq!(loose, Some(value), "{name} changed");
			assert_eq!(namespaced, None, "{name} namespaced");
		}
	}

	let added: Vec<_> = after
		.keys()
		.filter(|name| !before.contains_key(*name) && name.as_bytes().ne(LAYOUT))
		.collect();

	assert!(added.is_empty(), "translate wrote {added:?} into global");

	Ok(())
}

fn classed(payload: &[u8]) -> Vec<u8> { [&[1], payload].concat() }
