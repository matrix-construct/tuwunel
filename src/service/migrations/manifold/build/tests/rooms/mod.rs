use std::{collections::BTreeMap, pin::pin};

use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::RoomId;
use serde_json::json;
use tuwunel_core::Result;
use tuwunel_database::Database;

use super::{A, B, C, Cell};
use crate::{
	Services,
	integrity::manifold::walk,
	migrations::manifold::{
		build::{Built, Head, build_rooms},
		census::census,
		legacy::{
			Cells, Legacy,
			encode::{
				Entries, advance, connection, event, event_row, memo, pointer, snapshot,
				state_key,
			},
		},
		sink::Stage,
		tests::{config, event_id},
	},
	test_utils::{caught, failed_read, fixture, text},
};

// A room as the fixture writes it: its id, its first event, its snapshots in
// handle order as `(short, event)` entries beside its create, and its pointer.
type Written = (&'static str, u64, &'static [Layer], Option<u64>);

// A snapshot's handle and its entries, each event an offset from its room's
// first event.
type Layer = (u64, &'static [(u64, u64)]);

const STATEDIFF: &str = "shortstatehash_statediff";

const CREATE: (u64, Cell) = (1, ("m.room.create", ""));

// Every cell the fixture interns; short 5 aliases short 3's cell, and its
// forward row is the one kept.
const SHORTS: [(u64, Cell); 5] = [CREATE, (2, A), (3, B), (4, C), (5, B)];

// The last raw id the fixture writes, events and event rows included.
const LARGEST: u64 = 9999;

// A pointer whose snapshot does not decode.
const MALFORMED: u64 = 42;

const UNREFERENCED: u64 = 83;

const ROOMS: [Written; 8] = [
	(
		"!linear:x",
		100,
		&[(10, &[(2, 1)]), (11, &[(2, 2)]), (12, &[(2, 2), (4, 3)])],
		Some(12),
	),
	(
		"!detour:x",
		200,
		&[(20, &[(2, 1)]), (21, &[(2, 1), (3, 2)]), (22, &[(2, 1)])],
		Some(22),
	),
	(
		"!copy:x",
		300,
		&[(30, &[(2, 1)]), (31, &[(2, 2)]), (32, &[(2, 1), (3, 3)])],
		Some(31),
	),
	("!skipped:x", 400, &[(40, &[(2, 1)]), (41, &[(2, 1), (3, 2)])], Some(MALFORMED)),
	("!pointerless:x", 500, &[(50, &[(2, 1)]), (51, &[(2, 1), (4, 2)])], None),
	("!duplicate:x", 600, &[(60, &[(2, 1)]), (61, &[(2, 2), (2, 3)])], Some(61)),
	("!alias:x", 700, &[(70, &[(2, 1)]), (71, &[(2, 1), (3, 2), (5, 3)])], Some(71)),
	(
		"!held:x",
		800,
		&[
			(80, &[(2, 1)]),
			(81, &[(2, 2)]),
			(82, &[(2, 2), (3, 3)]),
			(UNREFERENCED, &[(2, 4)]),
		],
		Some(82),
	),
];

#[tokio::test]
async fn migrated_rooms_read_as_their_blobs() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	stored_rooms(services)?;

	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;
	let drawn = services
		.globals
		.pending_count()
		.end
		.saturating_add(1);

	let built = caught(
		build_rooms(&legacy, &census, &mut Stage::new(services)).try_collect::<BTreeMap<_, _>>(),
	)
	.await;

	let copied = Built {
		head: Some(Head { version: drawn, snapshot: 31 }),
		..built_at(drawn, 2, 2, 0)
	};

	let skipped = Built {
		skipped: true,
		chain: 2,
		..Built::default()
	};

	let expected = [
		(0, built_at(12, 3, 0, 0)),
		(1, built_at(22, 2, 1, 0)),
		(2, copied),
		(3, skipped),
		(4, built_at(51, 2, 0, 0)),
		(5, built_at(61, 2, 0, 1)),
		(6, built_at(71, 2, 0, 1)),
		(7, built_at(82, 3, 0, 0)),
	]
	.map(|(index, built)| (room(index), built));

	assert_eq!(
		(census.unplaced, census.damaged, census.ceiling, built),
		(1, 0, 82, Ok(expected.into())),
		"each placed room builds, one at a time, the malformed pointer's snapshot unplaced",
	);

	for (room_id, room) in &census.rooms {
		for &handle in &room.handles {
			let blob = text(
				legacy
					.full_state(handle)
					.map_ok(|snapshot| snapshot.state)
					.await,
			);

			let read = read_back(services, room_id, handle).await;

			assert_eq!(read, blob, "{room_id}'s {handle} reads as its blob");
		}
	}

	let copy = text(
		legacy
			.full_state(31)
			.map_ok(|snapshot| snapshot.state)
			.await,
	);

	assert_eq!(
		read_back(services, room(2), drawn).await,
		copy,
		"the copy reads as the pointer's snapshot",
	);

	for handle in [MALFORMED, UNREFERENCED] {
		assert_eq!(
			text(services.manifold.resolve(handle).await),
			Ok(None),
			"{handle}, unreadable or unreferenced, has no version",
		);
	}

	let counts = caught(walk(services, 8))
		.map_ok(|summary| summary.counts)
		.await;

	assert_eq!(
		counts,
		Ok([("pointer-not-newest", 2)].into()),
		"the walk finds the copy room's pointer, which the commit repoints, and the skipped \
		 room's, which stays",
	);

	Ok(())
}

#[tokio::test]
async fn a_failed_room_ends_the_stream() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	stored_rooms(services)?;

	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;

	legacy.read.fail();

	let stage = &mut Stage::new(services);
	let rooms = build_rooms(&legacy, &census, stage)
		.map_ok(|(room_id, _)| room_id)
		.map(text);

	let polled = caught(async {
		let rooms = pin!(rooms);
		let (first, rest) = rooms.into_future().await;
		let (second, _) = rest.into_future().await;

		Ok((first, second))
	})
	.await;

	assert_eq!(
		polled,
		Ok((Some(Err(failed_read().to_string())), None)),
		"the first room's failed read is the stream's last item",
	);

	Ok(())
}

/// Writes every fixture room's legacy rows, their holders, and the counter past
/// every raw id.
///
/// Event rows hold each snapshot no pointer, memo or connection holds.
fn stored_rooms(services: &Services) -> Result {
	let db = &services.db;

	for (short, (kind, key)) in SHORTS {
		state_key(db, short, kind, key);
	}

	for room in &ROOMS {
		written(db, room);
	}

	db[STATEDIFF].insert(&MALFORMED.to_be_bytes(), [0_u8; 3]);

	for handle in [10, 11, 20, 21, 30, 32, 40, 41, 50, 51, 60, 70_u64] {
		event_row(db, handle.saturating_add(9000), handle);
	}

	memo(db, &event_id(9800), 80);
	connection(db, b"c1", [(room(7), 81)])?;
	advance(services, LARGEST);

	Ok(())
}

/// Writes a room's create event, its snapshots and its pointer.
///
/// Each snapshot is a layer over the one before, and each event it newly names
/// is stored in the cell its short state key names.
fn written(db: &Database, &(room_id, first, layers, pointed): &Written) {
	let room_id = <&RoomId>::try_from(room_id).expect("a valid room id");
	let (create, create_cell) = CREATE;

	stored(db, room_id, first, create_cell);

	layers.iter().fold(None, |parent, &layer| {
		Some(layered(db, room_id, (create, first), parent.as_ref(), layer))
	});

	if let Some(handle) = pointed {
		pointer(db, room_id, handle);
	}
}

// Writes one snapshot over its parent, storing the events it newly names.
fn layered(
	db: &Database,
	room_id: &RoomId,
	create: (u64, u64),
	parent: Option<&(u64, Entries)>,
	(handle, entries): Layer,
) -> (u64, Entries) {
	let (_, first) = create;
	let state: Entries = entries
		.iter()
		.map(|&(short, offset)| (short, first.saturating_add(offset)))
		.chain([create])
		.collect();

	let base = parent.map(|(parent, base)| (*parent, base));

	state
		.iter()
		.filter(|&&entry| entry != create)
		.filter(|entry| base.is_none_or(|(_, base)| !base.contains(entry)))
		.for_each(|&(short, event)| stored(db, room_id, event, cell(short)));

	snapshot(db, handle, base, &state);

	(handle, state)
}

// Stores an event of a room's cell as an outlier, under its short id.
fn stored(db: &Database, room_id: &RoomId, n: u64, (kind, key): Cell) {
	let event_id = event_id(n);
	let pdu = json!({
		"event_id": event_id,
		"room_id": room_id,
		"type": kind,
		"state_key": key,
	});

	event(db, n, &event_id, &pdu, None);
}

fn room(index: usize) -> &'static RoomId {
	let (room_id, ..) = ROOMS[index];

	<&RoomId>::try_from(room_id).expect("a valid room id")
}

fn cell(short: u64) -> Cell {
	SHORTS
		.iter()
		.find(|&&(interned, _)| interned == short)
		.map(|&(_, cell)| cell)
		.expect("the fixture interns every short it writes")
}

// A room's build with a chain head at its tail.
fn built_at(head: u64, chain: u64, detours: u64, dropped: u64) -> Built {
	Built {
		head: Some(Head { version: head, snapshot: head }),
		chain,
		detours,
		dropped,
		..Built::default()
	}
}

/// Reads a handle's version back as cells.
///
/// A handle with no version, or whose version is another room's, reads as
/// `Ok(None)`; a failed read is its error as text.
async fn read_back(
	services: &Services,
	room_id: &RoomId,
	handle: u64,
) -> Result<Option<Cells>, String> {
	let manifold = &services.manifold;
	let version =
		text(manifold.resolve(handle).await)?.filter(|version| version.room_id == room_id);

	let Some(version) = version else {
		return Ok(None);
	};

	let cells = manifold
		.version_full(&version)
		.try_collect()
		.await;

	text(cells).map(Some)
}
