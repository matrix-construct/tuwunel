use futures::TryFutureExt;
use ruma::events::StateEventType;
use tuwunel_core::Result;

use super::{
	Layer, Legacy,
	encode::{Entries, blob, state_key},
};
use crate::{
	integrity::short_ids::state::Diff,
	migrations::manifold::tests::config,
	rooms::state_compressor::parse_compressed_state_event,
	test_utils::{failed_read, fixture, text},
};

const STATEDIFF: &str = "shortstatehash_statediff";
// A layer as a case compares it: its parent, additions and removals.
type Read = Layer<(Option<u64>, Entries, Entries)>;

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
