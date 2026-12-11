use ruma::{RoomId, room_id};
use tuwunel_core::Result;

use super::{BATCH, Sink, Stage};
use crate::{
	Services,
	migrations::manifold::tests::config,
	rooms::manifold::{At, Change, Put, Version, tests::writer::expected_rows, version_rows},
	test_utils::{ExpectedRow, fixture, text},
};

const FIRST: u64 = 1000;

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

fn taken<S, Puts>(mut sink: S, puts: Puts) -> Result<S>
where
	S: Sink,
	Puts: IntoIterator<Item = Put>,
{
	puts.into_iter()
		.try_for_each(|put| sink.put(put))?;

	Ok(sink)
}

fn ended<S: Sink>(mut sink: S) -> Result<S> {
	sink.room_done()?;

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
