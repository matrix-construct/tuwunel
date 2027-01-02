//! Helpers the migration's tests share, and the backstop's tests.
//!
//! The seed writes a store as a release before the migration left it: four
//! rooms whose state lives in the legacy columns, no digest rows, and one local
//! user. A fixture's first open creates every column, so only a later open can
//! tell a lost column.

mod boot;
mod entry;
mod knocked;
mod namespace;
mod repair;

use std::{array::from_fn, cell::Cell as StdCell, fmt::Write, iter::once};

use futures::TryStreamExt;
use ruma::{OwnedEventId, RoomId};
use serde_json::json;
use tuwunel_core::{
	Error, Result, arrayvec::ArrayString, err, itertools::Itertools, result::NotFound,
	utils::OptionExt,
};
use tuwunel_database::Database;

use super::{
	MARKER, SOURCES, backstop,
	build::build_rooms,
	census::{Census, census},
	legacy::{
		Cells, Legacy, Snapshot,
		encode::{Entries, advance, event, event_row, pointer, shortroomid, snapshot, state_key},
	},
	migrate, missing,
	sink::Sink,
};
pub(super) use crate::migrations::tests::{config, skipping};
use crate::{
	Services,
	migrations::{
		legacy_fresh,
		markers::{present as stamped, stamp as stamp_marker},
	},
	rooms::{
		manifold::{
			key::encoded_cmp,
			meta::{Kind, Meta},
			tests::writer::current_rows_of,
		},
		short::ShortStateHash,
	},
	test_utils::{alice, caught, failed_read, phased_fixture, refuses},
};

// A cell's type and state key.
pub(super) type Cell = (&'static str, &'static str);

// An event id's text: `$e`, a short id of up to 20 digits, then `:x`.
type EventIdText = ArrayString<24>;

// A snapshot's handle and its cells beside the create, as `(short state key,
// short event id)`.
pub(super) type Layer = (u64, &'static [(u64, u64)]);

pub(super) struct Seed {
	pub(super) room_id: &'static str,
	pub(super) shortroomid: u64,

	// The short id of the room's create event.
	pub(super) create: u64,

	// The room's snapshots, each a layer over the one before.
	pub(super) chain: &'static [Layer],
	pub(super) pointer: Option<u64>,

	// A handle whose blob is too short to decode.
	pub(super) malformed: Option<u64>,

	// Each `(short event id, snapshot)` of the room's event rows.
	pub(super) events: &'static [(u64, u64)],
}

// Stored order is `C`, `B`, `A`: a type sorts after its extensions, an empty state key last.
pub(super) const A: Cell = ("m.room.member", "");
pub(super) const B: Cell = ("m.room.member", "a");
pub(super) const C: Cell = ("m.room.member_x", "a");

// A cell of a third type, so a root can hold five cells.
const D: Cell = ("m.room.name", "");

// The create event's cell, under the short state key every fixture gives it.
pub(super) const CREATE: (u64, Cell) = (1, ("m.room.create", ""));

// A room whose pointer is its last snapshot.
pub(super) const LINEAR: &str = "!linear:localhost";

// A room whose pointer is not its last snapshot, so its state is copied.
pub(super) const COPIED: &str = "!copied:localhost";

// A room whose pointer names a blob that does not decode.
pub(super) const SKIPPED: &str = "!skipped:localhost";

// A room with snapshots but no pointer.
pub(super) const POINTERLESS: &str = "!pointerless:localhost";

const META: &str = "shortstatehash_statemeta";

// The columns the step writes.
const STATE_MAPS: [&str; 5] = [
	"roomcell_shorteventid",
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
	META,
];

// Above every raw id the seed writes.
const SEEDED_BELOW: u64 = 1_000;

// The handle of a meta row no seed writes, as a crashed attempt could leave one.
const STALE: u64 = 9_999;

// `A` and `B` sort in the opposite order to their short state keys.
const CELLS: [(u64, Cell); 5] = [CREATE, (2, A), (3, B), (4, C), (5, D)];

const MALFORMED: u64 = 32;

const SEEDS: [Seed; 4] = [
	Seed {
		room_id: LINEAR,
		shortroomid: 1,
		create: 101,
		chain: &[(10, &[(2, 11)]), (11, &[(2, 12)]), (12, &[(2, 12), (3, 13)])],
		pointer: Some(12),
		malformed: None,
		events: &[(102, 10), (103, 11)],
	},
	Seed {
		room_id: COPIED,
		shortroomid: 2,
		create: 201,
		chain: &[(20, &[(2, 21)]), (21, &[(2, 22)]), (22, &[(2, 21), (3, 23)])],
		pointer: Some(21),
		malformed: None,
		events: &[(202, 20), (203, 22)],
	},
	Seed {
		room_id: SKIPPED,
		shortroomid: 3,
		create: 301,
		chain: &[(30, &[(2, 31)]), (31, &[(2, 32)])],
		pointer: Some(MALFORMED),
		malformed: Some(MALFORMED),
		events: &[(302, 30), (303, 31)],
	},
	Seed {
		room_id: POINTERLESS,
		shortroomid: 4,
		create: 401,
		chain: &[(40, &[(2, 41)]), (41, &[(2, 42)])],
		pointer: None,
		malformed: None,
		events: &[(402, 40), (403, 41)],
	},
];

const STATEDIFF: &str = "shortstatehash_statediff";
const STATEKEY: &str = "statekey_shortstatekey";
const SHORTSTATEKEY: &str = "shortstatekey_statekey";
const DIGESTS: &str = "statehash_shortstatehash";
const POINTERS: &str = "roomid_shortstatehash";

#[test]
fn missing_names_the_first_column_the_open_did_not_find() {
	assert_eq!(missing(SOURCES, [true; 4]), None, "every column found");
	assert_eq!(
		missing(SOURCES, [true, false, true, false]),
		Some(STATEKEY),
		"the first one missing"
	);

	for (index, name) in [STATEDIFF, STATEKEY, SHORTSTATEKEY, DIGESTS]
		.into_iter()
		.enumerate()
	{
		let listed = from_fn(|column| column != index);

		assert_eq!(missing(SOURCES, listed), Some(name), "{name} not found");
	}
}

#[tokio::test]
async fn the_backstop_refuses_a_lost_column() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		let created = caught(backstop(services)).await;

		assert!(refuses(&created, STATEDIFF), "this start created every column: {created:?}");

		seed_store(services).await?;
		seed_rooms(services)?;

		return db.engine.sync();
	}

	assert_eq!(services.users.count().await, 1, "the seed makes one local user");

	let seeded = caught(backstop(services)).await;

	assert_eq!(seeded, Ok(()), "pointers beside no digest row pass");

	db[SHORTSTATEKEY].clear().await?;

	let emptied = caught(backstop(services)).await;

	assert!(refuses(&emptied, SHORTSTATEKEY), "an emptied dictionary: {emptied:?}");

	db[STATEDIFF].clear().await?;

	let unsnapshotted = caught(backstop(services)).await;

	assert!(refuses(&unsnapshotted, STATEDIFF), "emptied snapshots: {unsnapshotted:?}");

	stamp_marker(db, MARKER).await?;

	let migrated = caught(backstop(services)).await;

	assert_eq!(migrated, Ok(()), "the marker passes whatever the columns hold");

	db["global"].insert(b"marker_layout", [1_u8]);

	let namespaced = caught(backstop(services)).await;

	assert!(
		refuses(&namespaced, MARKER.name),
		"the namespace lacks the marker: {namespaced:?}"
	);

	Ok(())
}

#[tokio::test]
async fn a_repair_boot_keeps_the_listing_it_started_with() -> Result {
	let configs = |phase| match phase {
		| 0 => config(),
		| _ => config().merge(("rocksdb.repair", true)),
	};

	let Some((phase, fixture)) = phased_fixture(2, configs).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		seed_store(services).await?;
		seed_rooms(services)?;

		// Only a column with a table file outlives the repair.
		return db.engine.sort();
	}

	assert!(
		db.engine.existed_before_open(DIGESTS),
		"the digests were there before the repair"
	);

	let repaired = caught(backstop(services)).await;

	assert_eq!(repaired, Ok(()), "an empty column the repair dropped is not lost");

	db[STATEKEY].clear().await?;

	let emptied = caught(backstop(services)).await;

	assert!(refuses(&emptied, STATEKEY), "an emptied dictionary after a repair: {emptied:?}");

	db[POINTERS].clear().await?;

	let pointerless = caught(backstop(services)).await;

	assert_eq!(pointerless, Ok(()), "no room points at a state");

	Ok(())
}

#[tokio::test]
async fn a_repair_boot_refuses_a_column_lost_before_it() -> Result {
	let read_only = StdCell::new(false);
	let repair = || config().merge(("rocksdb.repair", true));
	let configs = |phase| {
		read_only.set(phase == 1);

		match phase {
			| 0 => config(),
			| 1 => repair().merge(("rocksdb.read_only", true)),
			| _ => repair(),
		}
	};

	let (phase, fixture) = match phased_fixture(3, configs).await {
		| Ok(Some(phase)) => phase,
		| Ok(None) => return Ok(()),
		// The read-only start's own open misses the empty columns its repair just dropped.
		| Err(error) if read_only.get() && lacks_family(&error) => return Ok(()),
		| Err(error) => return Err(error),
	};

	let services = &fixture.services;

	match phase {
		// A read-only start creates no column, so the digests stay lost.
		| 1 => Ok(()),
		| 0 => {
			seed_store(services).await?;
			seed_rooms(services)?;

			// Only a column with a table file outlives the repair.
			services.db.engine.sort()
		},
		| _ => {
			let lost = caught(backstop(services)).await;

			assert!(refuses(&lost, DIGESTS), "the digests were gone before the repair: {lost:?}");

			Ok(())
		},
	}
}

#[tokio::test]
async fn the_step_reads_back_before_it_returns() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	if phase == 0 {
		seed_store(services).await?;
		seed_rooms(services)?;

		return services.db.engine.sync();
	}

	migrate(services).await?;

	for handle in [10, 41] {
		let version = services.manifold.resolve(handle).await?;

		assert!(version.is_some(), "{handle} resolves after the step");
	}

	for (room_id, seeded) in [(LINEAR, 12), (SKIPPED, MALFORMED)] {
		let pointer = pointed(services, room_id).await?;

		assert_eq!(pointer, seeded, "{room_id} still points where the seed left it");
	}

	let copied = pointed(services, COPIED).await?;

	assert!(
		copied > SEEDED_BELOW,
		"{COPIED} points at its copy, above every handle: {copied}"
	);

	assert!(stamped(&services.db, MARKER).await?, "the step stamps its marker");

	services.manifold.meta_read.fail();

	let failed = caught(migrate(services)).await;
	let failed_read = failed_read().to_string();
	let read_back_failed = failed.as_ref().is_err_and(|error| {
		error.contains(&failed_read) && error.contains("No room points at migrated state")
	});

	assert!(
		read_back_failed,
		"a second step reads its rooms back before it publishes: {failed:?}"
	);

	Ok(())
}

async fn pointed(services: &Services, room_id: &'static str) -> Result<ShortStateHash> {
	services
		.state
		.get_room_shortstatehash(room(room_id))
		.await
}

/// Writes a store as a release before the state migration left it, with one
/// local user.
///
/// It holds no room; [`seed_rooms`] writes them.
pub(super) async fn seed_store(services: &Services) -> Result {
	legacy_fresh(services).await?;

	services.users.create(alice(), None, None).await
}

/// Writes the four rooms' legacy state, their create events and their
/// references.
///
/// Three rooms have a pointer; the fourth has snapshots but no pointer. No
/// snapshot has a digest row, as on a store whose rooms are all local.
pub(super) fn seed_rooms(services: &Services) -> Result {
	SEEDS
		.iter()
		.try_for_each(|seed| seed_room(services, seed.room_id))
}

/// Writes one of the four rooms, the dictionary included.
///
/// A room id no seed holds is an error.
pub(super) fn seed_room(services: &Services, room_id: &str) -> Result {
	let seed = SEEDS
		.iter()
		.find(|seed| seed.room_id == room_id)
		.ok_or_else(|| err!("No seed writes {room_id}."))?;

	write_room(services, seed);

	Ok(())
}

/// Writes a room as its seed describes it, the dictionary included.
///
/// Every snapshot in the room's chain holds the create's cell. Every raw id the
/// seed names must be below 1000. The counter is then advanced past 1000, as on
/// a store whose every handle and short id came from it.
pub(super) fn write_room(services: &Services, seed: &Seed) {
	let db = &services.db;
	let room_id = room(seed.room_id);
	let (create, create_cell) = CREATE;

	for (short, (kind, key)) in CELLS {
		state_key(db, short, kind, key);
	}

	shortroomid(db, room_id, seed.shortroomid);
	stored(db, room_id, seed.create, create_cell);
	seed.chain.iter().fold(None, |parent, &layer| {
		Some(layered(db, (create, seed.create), parent.as_ref(), layer))
	});

	if let Some(handle) = seed.malformed {
		db[STATEDIFF].insert(&handle.to_be_bytes(), [0_u8; 4]);
	}

	if let Some(handle) = seed.pointer {
		pointer(db, room_id, handle);
	}

	for &(shorteventid, handle) in seed.events {
		event_row(db, shorteventid, handle);
	}

	advance(services, SEEDED_BELOW);
}

/// Plants a meta row no seed writes.
///
/// Its handle is above every seeded one, so building the seeded rooms again
/// never writes over it: it is gone only once the step has cleared the map.
fn plant_stale(services: &Services) {
	let stale = Meta { room_id: room(LINEAR), kind: Kind::Chain }.encode();

	services.db[META].insert(&STALE.to_be_bytes(), stale);
}

/// Asserts every referenced snapshot reads through the state manifold as its
/// legacy snapshot does.
///
/// A room whose seed gave it a pointer to a readable snapshot also has its
/// current state compared with that snapshot, since a room whose state was
/// copied now points at the copy. Every room's rows of current state are its
/// pointer's state.
///
/// # Errors
///
/// A read fails.
pub(super) async fn assert_reads_as_blobs(services: &Services) -> Result {
	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;

	assert!(!census.rooms.is_empty(), "the store holds a room to compare");

	for (room_id, room) in &census.rooms {
		for &handle in &room.handles {
			let Snapshot { state, .. } = legacy.full_state(handle).await?;
			let migrated = migrated_state(services, handle).await?;

			assert_eq!(migrated, state, "{room_id}: {handle} reads as its snapshot");
		}

		assert_current_state(services, room_id).await?;

		let Some(seeded) = seeded_pointer(room_id) else {
			continue;
		};

		let Snapshot { state, .. } = legacy.full_state(seeded).await?;
		let Some(cells) = state else {
			continue;
		};

		let pointer = services
			.state
			.get_room_shortstatehash(room_id)
			.await?;

		let current = migrated_state(services, pointer).await?;

		assert_eq!(
			current,
			Some(cells),
			"{room_id}'s current state at {pointer} reads as its seeded snapshot {seeded}"
		);
	}

	Ok(())
}

/// Asserts a room's rows of current state hold the state its pointer names.
///
/// A room without a pointer, or whose pointer names no version, has none.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_current_state(services: &Services, room_id: &RoomId) -> Result {
	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.present()?;

	let state = pointer
		.try_map_async(|pointer| migrated_state(services, pointer))
		.await?
		.flatten();

	let (version, cells) = current_rows_of(services, room_id).await?;
	let cells: Cells = cells
		.into_iter()
		.sorted_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.collect();

	let expected = state
		.map(|state| (pointer, state))
		.unwrap_or_default();

	assert_eq!((version, cells), expected, "{room_id}'s current state is its pointer's");

	Ok(())
}

/// Returns the pointer `seed_room` gave a room, before any migration moved it.
///
/// A room no seed writes, and a seed without a pointer, give `None`.
pub(super) fn seeded_pointer(room_id: &RoomId) -> Option<ShortStateHash> {
	SEEDS
		.iter()
		.find(|seed| seed.room_id == room_id.as_str())
		.and_then(|seed| seed.pointer)
}

/// Builds every room of a census into a sink and returns the sink.
///
/// A success means the build ran to its last room; each room's result is
/// dropped.
///
/// # Errors
///
/// A read or a sink write fails.
pub(super) async fn drained<S: Sink + Send>(
	legacy: &Legacy,
	census: &Census,
	mut sink: S,
) -> Result<S> {
	build_rooms(legacy, census, &mut sink)
		.map_ok(drop)
		.try_collect::<()>()
		.await?;

	Ok(sink)
}

async fn migrated_state(services: &Services, handle: ShortStateHash) -> Result<Option<Cells>> {
	let Some(version) = services.manifold.resolve(handle).await? else {
		return Ok(None);
	};

	services
		.manifold
		.version_full(&version)
		.try_collect()
		.await
		.map(Some)
}

pub(super) fn room(room_id: &'static str) -> &'static RoomId {
	<&RoomId>::try_from(room_id).expect("a valid room id")
}

/// Stores an event of a room's cell as an outlier, under its short id.
///
/// `n` is both the event's short id and the number its event id is made from.
pub(super) fn stored(db: &Database, room_id: &RoomId, n: u64, (kind, key): Cell) {
	let event_id = event_id(n);
	let pdu = json!({
		"event_id": event_id,
		"room_id": room_id,
		"type": kind,
		"state_key": key,
	});

	event(db, n, &event_id, &pdu, None);
}

/// Stores an event of a cell as an outlier naming no room, as an old remote
/// knock stored the stripped events of its answer.
///
/// `n` is both the event's short id and the number its event id is made from.
pub(super) fn stripped(db: &Database, n: u64, (kind, key): Cell) {
	let event_id = event_id(n);
	let pdu = json!({
		"event_id": event_id,
		"type": kind,
		"state_key": key,
	});

	event(db, n, &event_id, &pdu, None);
}

pub(super) fn event_id(n: u64) -> OwnedEventId {
	OwnedEventId::try_from(event_id_text(n).as_str()).expect("a valid event id")
}

fn event_id_text(n: u64) -> EventIdText {
	let mut text = EventIdText::new();

	write!(text, "$e{n}:x").expect("the text of any short id's event id fits");

	text
}

// `create` pairs the create's short state key with its short event id.
fn layered(
	db: &Database,
	create: (u64, u64),
	parent: Option<&(u64, Entries)>,
	(handle, cells): Layer,
) -> (u64, Entries) {
	let state: Entries = cells
		.iter()
		.copied()
		.chain(once(create))
		.collect();

	let base = parent.map(|(parent, base)| (*parent, base));

	snapshot(db, handle, base, &state);

	(handle, state)
}

fn lacks_family(error: &Error) -> bool {
	error
		.to_string()
		.contains("Column family not found")
}
