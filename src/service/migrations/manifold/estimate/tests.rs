use futures::future::try_join5;
use tuwunel_core::Result;

use super::{Estimate, estimate};
use crate::{
	Services,
	migrations::{
		manifold::{
			MARKER,
			census::census,
			legacy::Legacy,
			sink::{Count, Total},
			tests::{
				LINEAR, Seed, config, drained, seed_room, seed_rooms, seed_store, write_room,
			},
		},
		markers::stamp as stamp_marker,
	},
	test_utils::{fixture, text},
};

const STATEDIFF: &str = "shortstatehash_statediff";
const MAIN: &str = "roomcellposition_shorteventid";
const SIDE: &str = "roomgroupcellposition_shorteventid";
const INDEX: &str = "roomposition_changedcells";
const META: &str = "shortstatehash_statemeta";
const CURRENT: &str = "roomcell_shorteventid";

// It sorts after LINEAR, whose current state is larger.
const STACKED: Seed = Seed {
	room_id: "!stacked:localhost",
	shortroomid: 5,
	create: 501,
	chain: &[
		(50, &[(2, 51), (3, 52), (4, 53), (5, 54)]),
		(51, &[(2, 51), (3, 52), (4, 53)]),
		(52, &[(2, 51), (3, 52)]),
		(53, &[(2, 51)]),
		(54, &[(2, 55)]),
		(55, &[(2, 56)]),
	],
	pointer: Some(55),
	malformed: None,
	events: &[(502, 50)],
};

// A layer over GAPPED's root whose parent reads but whose entries do not
// decode, so it places and does not read.
const UNDECODED: u64 = 64;

// A root naming two short state keys the dictionary does not hold, and an event
// row to `UNDECODED`.
const GAPPED: Seed = Seed {
	room_id: "!gapped:localhost",
	shortroomid: 6,
	create: 601,
	chain: &[(60, &[(2, 61), (8, 62), (9, 63)])],
	pointer: Some(60),
	malformed: None,
	events: &[(602, 60), (603, UNDECODED)],
};

#[tokio::test]
async fn an_empty_database_estimates_nothing() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;

	assert_eq!(
		text(estimate(services).await),
		Ok(Estimate::default()),
		"a store with no room state estimates nothing",
	);

	Ok(())
}

#[tokio::test]
async fn the_estimate_counts_rooms_and_current_state() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;
	seed_rooms(services)?;

	let counter = services.globals.current_count();
	let estimated = estimate(services).await?;
	let Estimate {
		rows,
		rooms,
		snapshots,
		largest_room,
		largest_state,
		layers,
		largest_read,
		dictionary,
		skipped,
		unreadable,
		dropped,
		unplaced,
		damaged,
	} = estimated;

	// LINEAR's pointer state is three cells and COPIED's two, each with a version
	// row; a version row is 26 bytes and a cell 40, `B`'s state key one more.
	assert_eq!(
		(rows.current, largest_state),
		(Total { rows: 7, bytes: 253 }, 3),
		"current state is counted for the two rooms whose pointer has a head",
	);

	assert_eq!(
		(rooms, snapshots, largest_room, layers, largest_read),
		(4, 10, 3, 11, 3),
		"four rooms claim ten snapshots, SKIPPED's pointer walked but unplaced",
	);

	assert_eq!(
		(skipped, unreadable, dropped, unplaced, damaged),
		(1, 0, 0, 1, 0),
		"SKIPPED's pointer is skipped and its snapshot unplaced",
	);

	assert!(dictionary > 0, "the dictionary the reader holds is counted");

	let after = services.globals.current_count();
	let empty = maps_are_empty(services).await?;

	assert_eq!(
		(after, empty),
		(counter, [true; 5]),
		"the estimate draws no count and writes no row",
	);

	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;
	let built = drained(&legacy, &census, Count::default()).await?;

	assert_eq!(rows, built, "the estimate's rows by map are the build's");

	Ok(())
}

#[tokio::test]
async fn the_working_set_counts_ancestors_and_the_largest_read() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;
	seed_room(services, LINEAR)?;
	write_room(services, &STACKED);

	let Estimate {
		snapshots,
		layers,
		largest_read,
		largest_state,
		..
	} = estimate(services).await?;

	// LINEAR adds three snapshots, three layers and a current state of three
	// cells.
	assert_eq!(
		(snapshots, layers, largest_read, largest_state),
		(5, 9, 5, 3),
		"the census walks the unreferenced layers, the root is the largest read, and the \
		 largest current state is not the last room's",
	);

	Ok(())
}

#[tokio::test]
async fn unreadable_snapshots_and_left_out_entries_count_apart() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let blob = [60_u64.to_be_bytes().as_slice(), &[0xFF; 3]].concat();

	seed_store(services).await?;
	write_room(services, &GAPPED);
	services.db[STATEDIFF].insert(&UNDECODED.to_be_bytes(), blob);

	let Estimate { snapshots, unreadable, dropped, rows, .. } = estimate(services).await?;

	// The root's two unnamed entries are left out of its read and of its current
	// state, which holds the create and `A` beside its version row.
	assert_eq!(
		(snapshots, unreadable, dropped, rows.current.rows),
		(2, 1, 2, 3),
		"a snapshot that does not read and the entries left out count apart",
	);

	Ok(())
}

#[tokio::test]
async fn a_migrated_database_is_not_estimated() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;
	seed_rooms(services)?;
	stamp_marker(&services.db, MARKER).await?;

	let refused = text(estimate(services).await);

	assert!(
		refused
			.as_ref()
			.is_err_and(|error| error.contains("already migrated")),
		"a migrated database refuses the estimate: {refused:?}",
	);

	Ok(())
}

async fn maps_are_empty(services: &Services) -> Result<[bool; 5]> {
	let db = &services.db;
	let (main, side, index, meta, current) = try_join5(
		db[MAIN].is_empty(),
		db[SIDE].is_empty(),
		db[INDEX].is_empty(),
		db[META].is_empty(),
		db[CURRENT].is_empty(),
	)
	.await?;

	Ok([main, side, index, meta, current])
}
