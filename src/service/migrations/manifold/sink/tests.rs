use std::sync::Arc;

use ruma::{RoomId, room_id};
use tuwunel_core::{Result, utils::TryReadyExt};
use tuwunel_database::{KeyVal, Map};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{BATCH, Count, Sink, Stage, Total};
use crate::{
	Services,
	migrations::manifold::{
		census::census,
		legacy::Legacy,
		tests::{config, drained, seed_rooms, seed_store},
	},
	rooms::manifold::{
		At, Change, Current, Put, Row, Version, current_rows,
		meta::Key,
		tests::{
			oracle::set,
			writer::{current_rows_of, expected_rows},
		},
		version_rows,
	},
	test_utils::{ExpectedRow, fixture, text},
};

const FIRST: u64 = 1000;

const MAIN: &str = "roomcellposition_shorteventid";
const SIDE: &str = "roomgroupcellposition_shorteventid";
const INDEX: &str = "roomposition_changedcells";
const META: &str = "shortstatehash_statemeta";
const CURRENT: &str = "roomcell_shorteventid";

#[tokio::test]
async fn a_full_batch_is_written_before_the_room_ends() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!r:x");
	let versions = BATCH
		.checked_div(2)
		.expect("a batch holds two rows a version");

	let last =
		FIRST.saturating_add(u64::try_from(versions).expect("a batch's versions fit in u64"));

	// Each version with no change writes its index and meta rows alone.
	let positions = FIRST..last;
	let puts = positions.flat_map(|position| version_rows(room_id, At::Chain(position), &[]));
	let stage = taken(Stage::new(services), puts)?;
	let filled = last.saturating_sub(1);

	assert_eq!(
		(resolved(services, FIRST).await, resolved(services, filled).await),
		(Ok(Some(chain(room_id, FIRST))), Ok(Some(chain(room_id, filled)))),
		"the batch's first and last versions read once it fills",
	);

	let stage = taken(stage, version_rows(room_id, At::Chain(last), &[]))?;

	assert_eq!(resolved(services, last).await, Ok(None), "the last version waits on the room");

	ended(stage)?;

	assert_eq!(
		resolved(services, last).await,
		Ok(Some(chain(room_id, last))),
		"the last version reads once the room ends",
	);

	Ok(())
}

/// Rows of both kinds fill one batch together, and go in its write.
///
/// A current state row completes the first batch, and a version's row the second.
#[tokio::test]
async fn a_full_batch_counts_current_state_rows() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!r:x");
	let almost = BATCH.saturating_sub(1);
	let next = FIRST.saturating_add(u64::try_from(BATCH).expect("a batch's rows fit in u64"));

	// Each version with no change writes its index and meta rows alone.
	let positions = FIRST..next;
	let puts = positions.flat_map(|position| version_rows(room_id, At::Chain(position), &[]));
	let stage = taken(Stage::new(services), puts.take(almost))?;

	assert_eq!(resolved(services, FIRST).await, Ok(None), "the batch lacks a row");

	let stage = filled(stage, current_rows(room_id, FIRST, []))?;

	assert_eq!(
		(resolved(services, FIRST).await, current_rows_of(services, room_id).await?),
		(Ok(Some(chain(room_id, FIRST))), (Some(FIRST), vec![])),
		"a current state row fills the batch, and is written with it",
	);

	let others = 2..BATCH;
	let cells: Vec<_> = others
		.map(|n| set("t", &format!("{n:04}"), 1))
		.collect();

	let rows = cells.iter().map(|(cell, event)| (cell, *event));
	let stage = filled(stage, current_rows(room_id, next, rows))?;
	let (version, _) = current_rows_of(services, room_id).await?;

	assert_eq!(version, Some(FIRST), "the second batch lacks a row");

	taken(stage, version_rows(room_id, At::Chain(next), &[]).take(1))?;

	let (version, held) = current_rows_of(services, room_id).await?;

	assert_eq!((version, held.len()), (Some(next), cells.len()), "a version's row fills it");

	Ok(())
}

#[tokio::test]
async fn rows_land_in_their_maps() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!r:x");
	let chain_at = At::Chain(FIRST);
	let side_at = At::Side {
		group: 2000,
		position: 2002,
		anchor: FIRST,
	};

	let cells: [Change; 2] = [
		(("m.room.member".into(), "@a:x".into()), Some(7)),
		(("m.room.name".into(), "".into()), Some(8)),
	];

	let side: [Change; 1] = [(("m.room.member".into(), "@a:x".into()), None)];
	let expected: Vec<_> = expected_rows(room_id, chain_at, &cells)
		.into_iter()
		.chain(expected_rows(room_id, side_at, &side))
		.collect();

	let puts =
		version_rows(room_id, chain_at, &cells).chain(version_rows(room_id, side_at, &side));

	taken(Stage::new(services), puts).and_then(ended)?;

	let read: Vec<_> = expected
		.iter()
		.map(|(map, key, _)| stored(services, map, key))
		.collect();

	assert_eq!(
		read, expected,
		"every row reads in its own map: main, index, side, meta and tail",
	);

	Ok(())
}

#[tokio::test]
async fn positions_come_from_the_global_counter() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let next = services.globals.pending_count().end;
	let expected = (Ok(next.saturating_add(1)), Ok(next.saturating_add(2)));
	let drawn = drawn_pair(Stage::new(services));

	assert_eq!(
		(text(drawn.0), text(drawn.1)),
		expected,
		"each draw takes the counter's next count",
	);

	Ok(())
}

#[test]
fn count_takes_each_row_in_its_own_map() -> Result {
	let room_id = room_id!("!r:x");
	let chain: [Change; 2] = [
		(("m.room.member".into(), "@a:x".into()), Some(7)),
		(("m.room.name".into(), "".into()), Some(8)),
	];

	let side: [Change; 1] = [(("m.room.member".into(), "@a:x".into()), None)];
	let continued = At::Side { group: 12, position: 14, anchor: 10 };
	let puts: Vec<_> = version_rows(room_id, At::Chain(10), &chain)
		.chain(version_rows(room_id, continued, &side))
		.collect();

	let sizes: Vec<_> = puts.iter().map(category_and_bytes).collect();
	let count = taken(Count::default(), puts)?;
	let expected = Count {
		main: total(&sizes, "main", 2),
		side: total(&sizes, "side", 1),
		index: total(&sizes, "index", 1),
		meta: total(&sizes, "meta", 2),
		tail: total(&sizes, "tail", 1),
		current: Total::default(),
	};

	assert_eq!(
		count, expected,
		"each row is counted in its own map, a tail row apart from meta"
	);

	let state: [(TypeStateKey, ShortEventId); 2] =
		[(("m.room.create".into(), "".into()), 1), (("m.room.name".into(), "".into()), 8)];

	let cells = || {
		state
			.iter()
			.map(|(cell, event)| (cell, Some(*event)))
	};

	let bytes = current_rows(room_id, 14, cells())
		.map(|current| current_size(&current))
		.sum();

	let current = Total { rows: 3, bytes };

	assert_eq!(
		filled(count, current_rows(room_id, 14, cells()))?,
		Count { current, ..expected },
		"a current state's rows add to the current total alone",
	);

	let drawn = drawn_pair(Count::default());

	assert_eq!(
		(text(drawn.0), text(drawn.1)),
		(Ok(u64::MAX), Ok(u64::MAX)),
		"every position the count gives is above every handle",
	);

	Ok(())
}

#[tokio::test]
async fn the_count_equals_what_the_stage_writes() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	seed_store(services).await?;
	seed_rooms(services)?;

	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;
	let counter = services.globals.current_count();
	let count = drained(&legacy, &census, Count::default()).await?;
	let dry = (services.globals.current_count(), scanned(services).await?);

	assert_eq!(dry, (counter, Count::default()), "the count draws no count and writes no row");
	assert!(
		[count.main, count.side, count.index, count.meta, count.current]
			.iter()
			.all(|total| total.rows > 0),
		"the seed writes rows in every map but the tails: {count:?}",
	);

	drained(&legacy, &census, Stage::new(services)).await?;

	assert_eq!(
		scanned(services).await?,
		count,
		"the stage writes, map by map, the rows and bytes the count counted",
	);

	Ok(())
}

fn taken<S, Puts>(sink: S, puts: Puts) -> Result<S>
where
	S: Sink,
	Puts: IntoIterator<Item = Put>,
{
	fed(sink, puts, S::put)
}

fn ended<S: Sink>(mut sink: S) -> Result<S> {
	sink.room_done()?;

	Ok(sink)
}

fn filled<S, Rows>(sink: S, rows: Rows) -> Result<S>
where
	S: Sink,
	Rows: IntoIterator<Item = Current>,
{
	fed(sink, rows, S::current)
}

fn fed<S, Rows>(mut sink: S, rows: Rows, take: fn(&mut S, Rows::Item) -> Result) -> Result<S>
where
	S: Sink,
	Rows: IntoIterator,
{
	rows.into_iter()
		.try_for_each(|row| take(&mut sink, row))?;

	Ok(sink)
}

fn drawn_pair<S: Sink>(mut sink: S) -> (Result<u64>, Result<u64>) {
	let first = sink.position();

	(first, sink.position())
}

async fn resolved(services: &Services, handle: u64) -> Result<Option<Version>, String> {
	text(services.manifold.resolve(handle).await)
}

fn chain(room_id: &RoomId, position: u64) -> Version {
	Version {
		room_id: room_id.to_owned(),
		at: At::Chain(position),
	}
}

fn stored(services: &Services, map: &'static str, key: &[u8]) -> ExpectedRow {
	let value = services.db[map]
		.get_blocking(key)
		.ok()
		.as_deref()
		.map(<[u8]>::to_vec);

	(map, key.into(), value)
}

fn category_and_bytes(put: &Put) -> (&'static str, u64) {
	let (map, key, value) = match put {
		| Put::Main(Row { key, value }) => ("main", key.len(), value.len()),
		| Put::Side(Row { key, value }) => ("side", key.len(), value.len()),
		| Put::Index(Row { key, value }) => ("index", key.len(), value.len()),
		| Put::Meta(Row { key, value }) => ("meta", key.len(), value.len()),
		| Put::Tail(Row { key, value }) => ("tail", key.len(), value.len()),
	};

	(map, bytes(key, value))
}

fn total(sizes: &[(&str, u64)], map: &str, rows: u64) -> Total {
	let bytes = sizes
		.iter()
		.filter(|&&(name, _)| name == map)
		.map(|&(_, bytes)| bytes)
		.sum();

	Total { rows, bytes }
}

fn current_size(current: &Current) -> u64 {
	match current {
		| Current::Cell(Row { key, value }) | Current::Version(Row { key, value }) =>
			bytes(key.len(), value.len()),
		| Current::Removed(_) => 0,
	}
}

// The rows and bytes the state maps hold, the meta map's tail rows apart.
async fn scanned(services: &Services) -> Result<Count> {
	let db = &services.db;
	let main = totalled(&db[MAIN]).await?;
	let side = totalled(&db[SIDE]).await?;
	let index = totalled(&db[INDEX]).await?;
	let (meta, tail) = meta_totals(&db[META]).await?;
	let current = totalled(&db[CURRENT]).await?;

	Ok(Count { main, side, index, meta, tail, current })
}

async fn totalled(map: &Arc<Map>) -> Result<Total> {
	map.raw_stream()
		.ready_try_fold(Total::default(), |total, (key, value)| Ok(added(total, key, value)))
		.await
}

async fn meta_totals(map: &Arc<Map>) -> Result<(Total, Total)> {
	map.raw_stream()
		.ready_try_fold((Total::default(), Total::default()), meta_row_added)
		.await
}

// A tail row's key is a group and a separator; a version row's is its handle.
fn meta_row_added(
	(meta, tail): (Total, Total),
	(key, value): KeyVal<'_>,
) -> Result<(Total, Total)> {
	Ok(match Key::decode(key)? {
		| Key::Version(_) => (added(meta, key, value), tail),
		| Key::Tail(_) => (meta, added(tail, key, value)),
	})
}

fn added(total: Total, key: &[u8], value: &[u8]) -> Total {
	let bytes = total
		.bytes
		.saturating_add(bytes(key.len(), value.len()));

	Total {
		rows: total.rows.saturating_add(1),
		bytes,
	}
}

fn bytes(key: usize, value: usize) -> u64 {
	u64::try_from(key.saturating_add(value)).expect("a row's length fits in u64")
}
