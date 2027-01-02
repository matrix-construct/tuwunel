use futures::TryFutureExt;
use tuwunel_core::{Err, Result};
use tuwunel_database::KeyBuf;

use super::{RESTORE_BACKUP, ROLLS_BACK, ReadBack, clear, commit, read_back, rollback_by};
use crate::{
	migrations::{
		FIX_PDU_MISSING_ROOM_ID,
		manifold::{
			MARKER,
			build::Head,
			census::census,
			legacy::{Legacy, encode::pointer},
			sink::Stage,
			tests::{COPIED, LINEAR, SKIPPED, config, drained, room, seed_rooms, seed_store},
		},
	},
	test_utils::{ExpectedRow, caught, expected_at_write, failed_read, fixture, phased_fixture},
};

const STATE_MAPS: [&str; 5] = [
	"roomcell_shorteventid",
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
	META,
];

const META: &str = "shortstatehash_statemeta";

// A group tail row's key: a position, then one byte past every version key.
const TAIL: [u8; 9] = [0, 0, 0, 0, 0, 0, 0, 7, 0xFF];

const LINEAGE: &[u8] = b"populate_userroomid_leftstate_table";

const UNPUBLISHED: &str = "No room points at migrated state";

const EARLIER: &str = "may already have written";

#[tokio::test]
async fn clear_empties_every_state_map() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	for map in STATE_MAPS {
		db[map].insert(b"planted", b"row");
	}

	db[META].insert(&TAIL, [1_u8]);

	clear(services).await?;

	for map in STATE_MAPS {
		assert!(db[map].is_empty().await?, "{map} holds no row after the clear");
	}

	Ok(())
}

#[tokio::test]
async fn read_back_compares_a_room_with_its_snapshot() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;
	seed_rooms(services)?;

	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;

	drained(&legacy, &census, Stage::new(services)).await?;

	let read = async |room_id: &'static str, version, snapshot| {
		let head = Head { version, snapshot };

		caught(read_back(services, &legacy, room(room_id), head)).await
	};

	assert_eq!(
		read(LINEAR, 12, 12).await,
		Ok(ReadBack::Matched),
		"a version reads as its snapshot"
	);

	let missing = read(LINEAR, 11, 12).await;
	let expected = ["!linear:localhost", " at 11 ", "snapshot 12", " 1 cells ", UNPUBLISHED];

	assert!(fails_with(&missing, &expected), "11 lacks a cell 12 holds: {missing:?}");

	assert!(
		fails_with(&missing, &["The release this database came from still opens it.", EARLIER]),
		"a local store at the legacy version rolls back: {missing:?}"
	);

	let replaced = read(LINEAR, 10, 11).await;

	assert!(
		fails_with(&replaced, &[" 1 cells "]),
		"10 holds another event for a cell: {replaced:?}"
	);

	let extra = read(LINEAR, 12, 11).await;

	assert!(fails_with(&extra, &[" 1 cells "]), "12 holds a cell 11 lacks: {extra:?}");

	let unresolved = read(LINEAR, 555, 12).await;

	assert!(
		fails_with(&unresolved, &["no migrated state", " at 555 ", UNPUBLISHED, EARLIER]),
		"a head with no version: {unresolved:?}"
	);

	assert_eq!(
		read(SKIPPED, 30, 32).await,
		Ok(ReadBack::Unreadable),
		"a snapshot that does not read is counted, not compared"
	);

	let global = &services.db["global"];

	services.globals.db.bump_database_version(22);
	global.insert(LINEAGE, b"");

	let lineage = read(LINEAR, 11, 12).await;

	assert!(
		fails_with(&lineage, &["The release this database came from still opens it."]),
		"a store above 17 holding the lineage key rolls back: {lineage:?}"
	);

	global.remove(LINEAGE);

	let imported = read(LINEAR, 11, 12).await;

	assert!(
		fails_with(&imported, &["needs the backup taken before the upgrade"]),
		"a store above 17 without the lineage key needs its backup: {imported:?}"
	);

	services.manifold.meta_read.fail();

	let failed = read(LINEAR, 12, 12).await;
	let failed_read = failed_read().to_string();
	let expected: [&str; 5] =
		["!linear:localhost", " at 12 ", &failed_read, UNPUBLISHED, EARLIER];

	assert!(
		fails_with(&failed, &expected),
		"a failed read names the room and its cause: {failed:?}"
	);

	Ok(())
}

#[tokio::test]
async fn the_commit_publishes_in_one_write() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	let (linear, copied) = (room(LINEAR), room(COPIED));

	seed_store(services).await?;
	db["global"].insert(LINEAGE, b"");
	pointer(db, linear, 12);
	pointer(db, copied, 21);

	let heads = [
		(linear, Head { version: 12, snapshot: 12 }),
		(copied, Head { version: 900, snapshot: 21 }),
	];

	let published = commit(services, &heads)
		.map_ok(|repointed| assert_eq!(repointed, 1, "only the copied room moves"));

	let seen = expected_at_write(services, &published_rows(), published).await?;

	assert_eq!(seen, [Some(true); 7], "every row lands in the commit's one write");

	let kept = services
		.state
		.get_room_shortstatehash(linear)
		.await?;

	assert_eq!(kept, 12, "a room whose head is its snapshot keeps its pointer");
	assert_eq!(
		services.globals.db.database_version().await,
		u64::MAX,
		"the version reads as the highest"
	);

	Ok(())
}

#[tokio::test]
async fn a_refused_commit_changes_nothing() -> Result {
	let read_only = config()
		.merge(("rocksdb.read_only", true))
		.merge(("database_migrations", false));

	let configs = move |phase| if phase == 0 { config() } else { read_only };
	let Some((phase, fixture)) = phased_fixture(2, configs).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		seed_store(services).await?;

		return services.db.engine.sync();
	}

	let heads = [(room(COPIED), Head { version: 900, snapshot: 21 })];
	let refused = caught(commit(services, &heads)).await;

	assert!(refused.is_err(), "a read-only store refuses the write: {refused:?}");
	assert_eq!(services.globals.db.database_version().await, 17, "the version is unchanged");

	Ok(())
}

#[test]
fn rollback_follows_the_lineage() {
	assert_eq!(rollback_by(Ok(17), Ok(false)), ROLLS_BACK, "a local store at 17");
	assert_eq!(rollback_by(Ok(22), Ok(true)), ROLLS_BACK, "the lineage key at 22");
	assert_eq!(rollback_by(Ok(18), Ok(true)), ROLLS_BACK, "the lineage key at 18");
	assert_eq!(rollback_by(failed(), Ok(true)), ROLLS_BACK, "the lineage key, no version");
	assert_eq!(rollback_by(Ok(18), Ok(false)), RESTORE_BACKUP, "another server's store at 18");
	assert_eq!(rollback_by(Ok(19), Ok(false)), RESTORE_BACKUP, "a version above 17, no key");
	assert_eq!(rollback_by(Ok(17), failed()), RESTORE_BACKUP, "the lineage key unread");
	assert_eq!(rollback_by(failed(), Ok(false)), RESTORE_BACKUP, "the version unread");
}

fn fails_with<T>(result: &Result<T, String>, parts: &[&str]) -> bool {
	result
		.as_ref()
		.is_err_and(|error| parts.iter().all(|part| error.contains(part)))
}

fn failed<T>() -> Result<T> { Err!("the read failed") }

fn published_rows() -> [ExpectedRow; 7] {
	let key = KeyBuf::from_slice;
	let fixed = FIX_PDU_MISSING_ROOM_ID.name.as_bytes();

	[
		(
			"roomid_shortstatehash",
			key(COPIED.as_bytes()),
			Some(900_u64.to_be_bytes().into()),
		),
		("global", key(b"version"), Some([0xFF; 8].into())),
		("global", key(b"marker_layout"), Some([1].into())),
		("global", key(LINEAGE), None),
		("stepid_marker", key(MARKER.name.as_bytes()), Some([4].into())),
		("stepid_marker", key(fixed), Some([1].into())),
		("global", key(fixed), None),
	]
}
