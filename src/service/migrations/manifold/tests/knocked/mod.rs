//! Tests the state migration on the rooms an old remote knock left, whose
//! state holds no create event, or one stored without its room.
//!
//! An old knock kept the answer's stripped events, then the state they made,
//! then that state with the knock, and pointed the room at the last.

use std::collections::BTreeSet;

use futures::{TryFutureExt, TryStreamExt};
use tuwunel_core::{Result, utils::IterStream};
use tuwunel_database::Database;
use tuwunel_matrix::TypeStateKey;

use super::{
	B, CELLS, CREATE, Cell, D, Layer, SEEDED_BELOW, config, migrated_state, room, seed_store,
	stored, stripped,
};
use crate::{
	Services,
	integrity::{Summary, manifold::walk},
	migrations::{
		conduit::migrate_pdus,
		manifold::{
			legacy::{
				Legacy, Snapshot,
				encode::{Entries, advance, event_row, pointer, snapshot, state_key},
			},
			migrate,
		},
	},
	rooms::manifold::{At, Prepared, Version},
	test_utils::{caught, fixture},
};

struct Knock {
	room_id: &'static str,

	// The answer's state; the state with the knock takes the next handle.
	answer: Layer,

	// The knock event's short id.
	event: u64,
}

const CREATELESS: Knock = Knock {
	room_id: "!createless:localhost",
	answer: (60, &[(5, 601)]),
	event: 602,
};

const STRIPPED: Knock = Knock {
	room_id: "!stripped:localhost",
	answer: (70, &[(1, 701), (5, 702)]),
	event: 703,
};

// The stripped shape again, from a knock made after the room id repair ran.
const LATE: Knock = Knock {
	room_id: "!late:localhost",
	answer: (80, &[(1, 801), (5, 802)]),
	event: 803,
};

// Two rooms whose knocks were both cut short at one empty answer.
const TWINS: [&str; 2] = ["!twin_a:localhost", "!twin_b:localhost"];

const TWINS_STATE: u64 = 90;

// Each room, the snapshot its pointer named, and whether that holds a name.
const ROOMS: [(&str, u64, bool); 5] = [
	(CREATELESS.room_id, 61, true),
	(STRIPPED.room_id, 71, true),
	(LATE.room_id, 81, true),
	(TWINS[0], TWINS_STATE, false),
	(TWINS[1], TWINS_STATE, false),
];

#[tokio::test]
async fn rooms_an_old_knock_left_migrate_and_take_a_join() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;
	knocked(services).await?;

	let migrated = caught(migrate(services)).await;

	assert_eq!(migrated, Ok(()), "the step migrates the rooms");

	let legacy = Legacy::open(services).await?;
	let copies: BTreeSet<_> = ROOMS
		.into_iter()
		.try_stream()
		.and_then(|(room_id, seeded, _)| copied(services, &legacy, room_id, seeded))
		.try_collect()
		.await?;

	assert_eq!(copies.len(), ROOMS.len(), "no two rooms share a version: {copies:?}");

	let walked = caught(walk(services, 8))
		.map_ok(|Summary { counts, samples }| (counts, naming(&samples)))
		.await;

	assert_eq!(
		walked,
		Ok(([("misfiled-event", 7)].into(), [1, 2, 2, 0, 0])),
		"the walk finds only the stripped events, whose stored copies do not name the room: \
		 each room's own, and two in the room made up for the stripped create"
	);

	for (room_id, _, named) in ROOMS {
		assert_joins(services, room_id, named).await?;
	}

	Ok(())
}

fn naming(samples: &[String]) -> [usize; ROOMS.len()] {
	ROOMS.map(|(room_id, ..)| {
		samples
			.iter()
			.filter(|sample| sample.contains(room_id))
			.count()
	})
}

async fn knocked(services: &Services) -> Result {
	let db = &services.db;

	for (short, (kind, key)) in CELLS {
		state_key(db, short, kind, key);
	}

	knock(db, &CREATELESS);
	knock(db, &STRIPPED);
	migrate_pdus(services).await?;
	knock(db, &LATE);

	snapshot(db, TWINS_STATE, None, &Entries::new());

	for twin in TWINS {
		pointer(db, room(twin), TWINS_STATE);
	}

	advance(services, SEEDED_BELOW);

	Ok(())
}

// Writes a room in the order an old knock did, its events before their states.
fn knock(db: &Database, &Knock { room_id, answer: (handle, cells), event }: &Knock) {
	let room_id = room(room_id);
	let with_knock = handle.saturating_add(1);
	let answer: Entries = cells.iter().copied().collect();
	let state: Entries = cells
		.iter()
		.copied()
		.chain([(3, event)])
		.collect();

	for (short, (kind, key)) in CELLS {
		cells
			.iter()
			.filter(|&&(cell, _)| cell == short)
			.for_each(|&(_, event)| stripped(db, event, (kind, key)));
	}

	stored(db, room_id, event, B);
	snapshot(db, handle, None, &answer);
	snapshot(db, with_knock, Some((handle, &answer)), &state);
	event_row(db, event, handle);
	pointer(db, room_id, with_knock);
}

async fn copied(
	services: &Services,
	legacy: &Legacy,
	room_id: &'static str,
	seeded: u64,
) -> Result<u64> {
	let room_id = room(room_id);
	let Snapshot { state, .. } = legacy.full_state(seeded).await?;
	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let version = services.manifold.resolve(pointer).await?;
	let current = migrated_state(services, pointer).await?;
	let own = Version {
		room_id: room_id.to_owned(),
		at: At::Chain(pointer),
	};

	assert!(pointer > SEEDED_BELOW, "{room_id} points at its copy: {pointer}");
	assert_eq!(version, Some(own), "{room_id}'s copy is a chain version of its own");
	assert_eq!(current, state, "{room_id} at {pointer} reads as its snapshot {seeded}");

	Ok(pointer)
}

async fn assert_joins(services: &Services, room_id: &'static str, named: bool) -> Result {
	let joined = [(cell(CREATE.1), 901), (cell(B), 902)];
	let state = joined.iter().map(|(cell, event)| (cell, *event));
	let prepared = services
		.manifold
		.prepare_full(room(room_id), state)
		.await?;

	let Prepared::New(version) = prepared else {
		panic!("{room_id} takes the join's state as a new version");
	};

	let removed = named.then(|| (cell(D), None));
	let expected: Vec<_> = joined
		.into_iter()
		.map(|(cell, event)| (cell, Some(event)))
		.chain(removed)
		.collect();

	assert_eq!(version.changes(), expected, "{room_id}'s changes under the join");

	Ok(())
}

fn cell((kind, state_key): Cell) -> TypeStateKey { (kind.into(), state_key.into()) }
