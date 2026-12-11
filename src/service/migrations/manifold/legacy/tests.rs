use std::time::Duration;

use futures::{StreamExt, TryFutureExt, TryStreamExt};
use ruma::events::StateEventType;
use tokio::time::timeout;
use tuwunel_core::{Result, itertools::Itertools, utils::IterStream};
use tuwunel_matrix::TypeStateKey;

use super::{
	Cells, Layer, Legacy,
	encode::{Entries, blob, snapshot, state_key},
};
use crate::{
	Services,
	integrity::short_ids::state::Diff,
	migrations::manifold::tests::config,
	rooms::{manifold::key::encoded_cmp, state_compressor::parse_compressed_state_event},
	test_utils::{failed_read, fixture, text},
};

const STATEDIFF: &str = "shortstatehash_statediff";
const STATEKEY: &str = "statekey_shortstatekey";

// Cells whose stored order differs from their order as strings.
const CELLS: [(u64, &str, &str); 6] = [
	(1, "t", ""),
	(2, "t", "a"),
	(3, "t", "aa"),
	(4, "ta", "a"),
	(5, "m.room.member", "@a:x"),
	(6, "m.room.name", ""),
];

// A layer as a case compares it: its parent, additions and removals.
type Read = Layer<(Option<u64>, Entries, Entries)>;

// A snapshot as a case compares it: its handle, its cells and what it left out.
type State = (u64, Option<Cells>, u64);

#[tokio::test]
async fn layers_tell_found_missing_and_malformed() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let root: Entries = [(1, 501), (2, 502)].into();
	let added: Entries = [(3, 513)].into();
	let removed: Entries = [(1, 501)].into();
	let dangling: Vec<u8> = [50_u64, 3, 533, 0]
		.into_iter()
		.flat_map(u64::to_be_bytes)
		.collect();

	blob(db, 50, None, &root, &Entries::new());
	blob(db, 51, Some(50), &added, &removed);
	db[STATEDIFF].insert(&52_u64.to_be_bytes(), [0, 0, 0, 1]);
	db[STATEDIFF].insert(&53_u64.to_be_bytes(), dangling);

	let legacy = Legacy::open(services).await?;
	let cases = [
		(50, Read::Found((None, root, Entries::new())), Layer::Found(None), "a root"),
		(51, Read::Found((Some(50), added, removed)), Layer::Found(Some(50)), "a child"),
		(59, Read::Missing, Layer::Missing, "an unused handle"),
		(52, Read::Malformed, Layer::Malformed, "a value shorter than its parent"),
		(53, Read::Malformed, Layer::Found(Some(50)), "a separator with nothing after it"),
	];

	for (handle, layer, parent, case) in cases {
		let read_parent = legacy.parent(handle).await;

		assert_eq!(read(&legacy, handle).await, Ok(layer), "{case} reads its layer as such");
		assert_eq!(text(read_parent), Ok(parent), "{case} reads its parent as such");
	}

	legacy.read.fail();

	let failed = Some(failed_read().to_string());
	let read_parent = legacy.parent(50).await;

	assert_eq!(read(&legacy, 50).await.err(), failed, "a failed layer read is an error");
	assert_eq!(text(read_parent).err(), failed, "a failed parent read is an error");

	Ok(())
}

#[tokio::test]
async fn the_dictionary_names_cells_as_todays_reader() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;
	let cells = [
		(900_001, "m.room.create", ""),
		(900_002, "m.room.member", "@alice:x"),
		(900_003, "m.room.member_x", "a"),
	];

	for (short, kind, key) in cells {
		state_key(db, short, kind, key);
	}

	db["shortstatekey_statekey"].insert(&900_004_u64.to_be_bytes(), [0xC3, 0x28]);
	db["statekey_shortstatekey"].put_raw(("m.room.topic", ""), [0, 0, 0, 1]);

	let legacy = Legacy::open(services).await?;

	for (short, ..) in cells {
		let today = services
			.short
			.get_statekey_from_short(short)
			.await
			.ok();

		assert!(today.is_some(), "today's reader names short key {short}");
		assert_eq!(
			legacy.dictionary.cell(short),
			today,
			"short key {short} names the cell today's reader names",
		);
	}

	assert_eq!(
		legacy.dictionary.cell(900_004),
		None,
		"a name that does not parse names nothing",
	);

	assert_eq!(legacy.dictionary.cell(900_005), None, "an absent short key names nothing");

	let forward = [
		(
			StateEventType::RoomMember,
			"@alice:x",
			Layer::Found(900_002),
			"an interned cell",
		),
		(StateEventType::RoomName, "", Layer::Missing, "a cell never interned"),
		(StateEventType::RoomTopic, "", Layer::Malformed, "a four-byte forward value"),
	];

	for (kind, key, expected, case) in forward {
		let short = legacy.shortstatekey(&kind, key).await;

		assert_eq!(text(short), Ok(expected), "{case} reads its forward key as such");
	}

	legacy.read.fail();

	let failed = legacy
		.shortstatekey(&StateEventType::RoomMember, "@alice:x")
		.await;

	assert_eq!(
		text(failed),
		Err(failed_read().to_string()),
		"a failed forward read is an error",
	);

	Ok(())
}

#[tokio::test]
async fn open_reads_the_legacy_columns() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	// Live column descriptors leave the absent-column refusal unreachable here.
	let opened = Legacy::open(&fixture.services).await.map(drop);

	assert_eq!(text(opened), Ok(()), "a fresh database opens its legacy columns");

	Ok(())
}

#[tokio::test]
async fn full_states_read_as_the_compressor_does() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	intern(services, &CELLS);
	blob(db, 70, None, &[(1, 701), (2, 702), (3, 703)].into(), &[(2, 702)].into());
	blob(db, 71, Some(70), &[(4, 714)].into(), &[(1, 701)].into());
	blob(db, 72, Some(71), &[(5, 725)].into(), &[(5, 725)].into());

	let base: Entries = [(2, 702), (3, 703), (4, 714)].into();
	let chain: [Entries; 6] = [
		[(1, 731), (2, 702), (3, 703), (4, 714)].into(),
		[(1, 731), (2, 742), (3, 703), (4, 714)].into(),
		[(1, 731), (2, 742), (4, 714)].into(),
		[(1, 731), (2, 742), (4, 714), (5, 765)].into(),
		[(1, 731), (2, 742), (4, 774), (5, 765)].into(),
		[(1, 731), (2, 742), (4, 774), (5, 765), (6, 786)].into(),
	];

	let handles = 73..;

	chain
		.iter()
		.zip(handles.clone())
		.fold((72, &base), |(parent, state), (next, handle)| {
			snapshot(db, handle, Some((parent, state)), next);
			(handle, next)
		});

	let legacy = Legacy::open(services).await?;
	let descendants = handles
		.take(chain.len())
		.map(|handle| (handle, "a chain of six layers"));

	let cases = [
		(70, "a root, its removals ignored"),
		(71, "a child"),
		(72, "a layer adding and removing one entry"),
	]
	.into_iter()
	.chain(descendants);

	for (handle, case) in cases {
		let today = today(services, handle).await?;

		assert_eq!(
			state(&legacy, handle).await,
			Ok((handle, Some(today), 0)),
			"{case} at {handle} reads as the compressor reads it",
		);
	}

	Ok(())
}

#[tokio::test]
async fn an_unreadable_layer_leaves_no_state() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	// A parent, then one byte where an entry's sixteen belong.
	let malformed: Vec<u8> = 81_u64
		.to_be_bytes()
		.into_iter()
		.chain([7])
		.collect();

	intern(services, &CELLS);
	blob(db, 80, Some(89), &[(1, 801)].into(), &Entries::new());
	blob(db, 81, None, &[(1, 811)].into(), &Entries::new());
	db[STATEDIFF].insert(&82_u64.to_be_bytes(), malformed);
	blob(db, 83, Some(82), &[(2, 832)].into(), &Entries::new());
	blob(db, 84, Some(85), &[(1, 841)].into(), &Entries::new());
	blob(db, 85, Some(84), &[(2, 852)].into(), &Entries::new());

	let legacy = Legacy::open(services).await?;
	let cases = [
		(80, "a missing parent"),
		(83, "a malformed middle layer"),
		(84, "a two-layer cycle"),
	];

	for (handle, case) in cases {
		let read = timeout(Duration::from_secs(10), state(&legacy, handle)).await;

		assert_eq!(read, Ok(Ok((handle, None, 0))), "{case} leaves no state");
	}

	legacy.read.fail();
	assert_eq!(
		state(&legacy, 81).await,
		Err(failed_read().to_string()),
		"a failed layer read is an error",
	);

	Ok(())
}

#[tokio::test]
async fn a_duplicate_keeps_todays_point_read() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	intern(services, &CELLS);
	blob(&services.db, 100, None, &[(5, 5), (5, 7), (6, 9)].into(), &Entries::new());

	let legacy = Legacy::open(services).await?;
	let cells = vec![(cell("m.room.member", "@a:x"), 5), (cell("m.room.name", ""), 9)];

	assert_eq!(
		state(&legacy, 100).await,
		Ok((100, Some(cells), 1)),
		"the lowest event under a short key is kept, the other left out",
	);

	let point_read = services
		.state_accessor
		.state_get_shortid(100, &StateEventType::RoomMember, "@a:x")
		.await;

	assert_eq!(text(point_read), Ok(5), "today's point read returns the event kept");

	Ok(())
}

#[tokio::test]
async fn an_alias_collision_keeps_the_forward_key() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	intern(services, &[(1, "t", ""), (20, "t", "a"), (21, "t", "a")]);
	blob(db, 90, None, &[(20, 9), (21, 3)].into(), &Entries::new());
	blob(db, 91, None, &[(1, 11), (99, 12)].into(), &Entries::new());
	blob(db, 92, None, &[(20, 3), (21, 9)].into(), &Entries::new());

	let legacy = Legacy::open(services).await?;
	let alias = |handle, event| Ok((handle, Some(vec![(cell("t", "a"), event)]), 1));

	assert_eq!(
		state(&legacy, 90).await,
		alias(90, 3),
		"the entry under the forward key is kept"
	);

	db[STATEKEY].put(("t", "a"), 22_u64);
	assert_eq!(
		state(&legacy, 90).await,
		alias(90, 9),
		"a forward key naming neither keeps the highest event",
	);

	assert_eq!(
		state(&legacy, 92).await,
		alias(92, 9),
		"the highest event is kept under the higher short key too",
	);

	db[STATEKEY].put_raw(("t", "a"), [0, 0, 0, 1]);
	assert_eq!(
		state(&legacy, 90).await,
		alias(90, 9),
		"a forward key that does not decode keeps the highest event",
	);

	assert_eq!(
		state(&legacy, 91).await,
		Ok((91, Some(vec![(cell("t", ""), 11)]), 1)),
		"an entry whose short key names no cell is left out",
	);

	Ok(())
}

#[tokio::test]
async fn cells_come_in_stored_order() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	intern(services, &CELLS);
	blob(
		&services.db,
		110,
		None,
		&[(1, 1), (2, 2), (3, 3), (4, 4)].into(),
		&Entries::new(),
	);

	let legacy = Legacy::open(services).await?;
	let cells = vec![
		(cell("ta", "a"), 4),
		(cell("t", "aa"), 3),
		(cell("t", "a"), 2),
		(cell("t", ""), 1),
	];

	assert_eq!(
		state(&legacy, 110).await,
		Ok((110, Some(cells), 0)),
		"cells come in the order their keys are stored",
	);

	Ok(())
}

async fn read(legacy: &Legacy, handle: u64) -> Result<Read, String> {
	let as_read = |layer| match layer {
		| Layer::Missing => Layer::Missing,
		| Layer::Malformed => Layer::Malformed,
		| Layer::Found(Diff { parent, added, removed }) =>
			Layer::Found((parent, entries(&added), entries(&removed))),
	};

	let layer = legacy.layer(handle).map_ok(as_read).await;

	text(layer)
}

fn entries<'a, Rows>(state: Rows) -> Entries
where
	Rows: IntoIterator<Item = &'a [u8; 16]>,
{
	state
		.into_iter()
		.copied()
		.map(parse_compressed_state_event)
		.collect()
}

fn intern(services: &Services, cells: &[(u64, &str, &str)]) {
	for &(short, kind, key) in cells {
		state_key(&services.db, short, kind, key);
	}
}

fn cell(kind: &str, key: &str) -> TypeStateKey { (kind.into(), key.into()) }

async fn state(legacy: &Legacy, handle: u64) -> Result<State, String> {
	let snapshot = legacy
		.full_state(handle)
		.map_ok(|snapshot| (snapshot.handle, snapshot.state, snapshot.dropped))
		.await;

	text(snapshot)
}

// The legacy compressor gives the expected state, filed in stored cell order.
async fn today(services: &Services, handle: u64) -> Result<Cells> {
	let frames = services
		.state_compressor
		.load_shortstatehash_info(handle)
		.await?;

	let state = frames
		.last()
		.map(|frame| frame.full_state.clone())
		.unwrap_or_default();

	let cells: Cells = state
		.iter()
		.copied()
		.map(parse_compressed_state_event)
		.stream()
		.then(async |(short, event)| {
			services
				.short
				.get_statekey_from_short(short)
				.map_ok(|cell| (cell, event))
				.await
		})
		.try_collect()
		.await?;

	let sorted = cells
		.into_iter()
		.sorted_by(|(cell, _), (next, _)| encoded_cmp(cell, next))
		.collect();

	Ok(sorted)
}
