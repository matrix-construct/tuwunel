use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment, result::NotFound};
use tuwunel_database::{Interfix, KeyBuf, serialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Current, Put, Row, current_rows, version_rows};
use crate::{
	rooms::manifold::{
		At, Version,
		index::{Changed, MAX_CELLS},
		key::{CellValue, IndexKey, MainKey, Position, SideKey, decode_cell},
		meta::{Kind, Meta, TailKey, Value as MetaValue, decode_tail, encode_tail},
		tests::{
			delta_of,
			oracle::{Oracle, TYPES, set, unset},
			sweep,
			writer::{assert_versions, version, write_rows},
		},
	},
	test_utils::fixture,
};

const MEMBER: &str = TYPES[0];
const MEMBER_X: &str = TYPES[1];

#[test]
fn chain_rows_name_cells_index_and_meta() -> Result {
	let room_id = room_id!("!r:x");
	let changes = [set(MEMBER_X, "a", 3), set(MEMBER, "a", 1), unset(MEMBER, "b")];
	let rows: Vec<_> = version_rows(room_id, At::Chain(10), &changes).collect();
	let [
		Put::Main(extension),
		Put::Main(added),
		Put::Main(removed),
		Put::Index(index),
		Put::Meta(meta),
	] = rows.as_slice()
	else {
		panic!("a chain version writes its cells, an index row and a meta row: {rows:?}");
	};

	let main =
		|kind, state_key| serialize_key::<MainKey<'_>>((room_id, kind, state_key, Position(10)));

	assert_eq!(cell(extension), (main(MEMBER_X, "a")?, Some(3)), "a type's extension first");
	assert_eq!(cell(added), (main(MEMBER, "a")?, Some(1)), "a set cell holds its event");
	assert_eq!(cell(removed), (main(MEMBER, "b")?, None), "an unset cell holds nothing");
	assert_eq!(
		index.key,
		serialize_key::<IndexKey<'_>>((room_id, Position(10)))?,
		"the index row is keyed by the room and position",
	);

	let Changed::Sparse(cells) = Changed::decode(&index.value)? else {
		panic!("a chain version's index row is sparse");
	};

	assert_eq!(
		cells.collect::<Result<Vec<_>>>()?,
		[(MEMBER_X, "a"), (MEMBER, "a"), (MEMBER, "b")],
		"the index names the changed cells in stored order",
	);

	assert_eq!(*meta.key, 10_u64.to_be_bytes(), "the meta row is keyed by the handle");
	assert_eq!(
		Meta::decode(&meta.value)?,
		Meta { room_id, kind: Kind::Chain },
		"a chain version's meta row",
	);

	Ok(())
}

fn cell(Row { key, value }: &Row<CellValue>) -> (KeyBuf, Option<ShortEventId>) {
	let event = decode_cell(value).expect("a cell row's value decodes");

	(key.clone(), event)
}

#[test]
fn side_rows_carry_their_group_and_a_moved_tail() -> Result {
	let room_id = room_id!("!r:x");
	let changes = [set(MEMBER, "a", 1)];
	let first = At::Side { group: 12, position: 12, anchor: 10 };
	let rows: Vec<_> = version_rows(room_id, first, &changes).collect();
	let [Put::Side(side), Put::Meta(meta)] = rows.as_slice() else {
		panic!("a group's first version writes its cells and its meta row: {rows:?}");
	};

	let side_key =
		|position| serialize_key::<SideKey<'_>>((room_id, 12, MEMBER, "a", Position(position)));

	assert_eq!(cell(side), (side_key(12)?, Some(1)), "a side cell lands in its group");
	assert_side_meta(room_id, meta, 12)?;

	let continued = At::Side { group: 12, position: 14, anchor: 10 };
	let rows: Vec<_> = version_rows(room_id, continued, &changes).collect();
	let [Put::Side(side), Put::Meta(meta), Put::Tail(tail)] = rows.as_slice() else {
		panic!("a continuation also writes its group's tail row: {rows:?}");
	};

	assert_eq!(cell(side), (side_key(14)?, Some(1)), "a continuation's cell, at its position");
	assert_side_meta(room_id, meta, 14)?;
	assert_eq!(
		tail.key,
		serialize_key::<TailKey>((12, Interfix))?,
		"the tail row is keyed by the group",
	);

	assert_eq!(tail.value, encode_tail(14), "the tail row holds the continuation's position");

	Ok(())
}

fn assert_side_meta(room_id: &RoomId, meta: &Row<MetaValue>, handle: u64) -> Result {
	let kind = Kind::Side { group: 12, anchor: 10 };

	assert_eq!(*meta.key, handle.to_be_bytes(), "the meta row is keyed by the handle");
	assert_eq!(Meta::decode(&meta.value)?, Meta { room_id, kind }, "a side version's meta row");

	Ok(())
}

#[test]
fn an_empty_chain_version_writes_a_zero_entry_index() {
	let room_id = room_id!("!r:x");
	let rows: Vec<_> = version_rows(room_id, At::Chain(20), &[]).collect();
	let [Put::Index(index), Put::Meta(_)] = rows.as_slice() else {
		panic!("an empty chain version writes an index row and a meta row: {rows:?}");
	};

	assert_eq!(*index.value, [0x00], "the index row names no cell, and is not dense");

	let changes: Vec<_> = (0..=MAX_CELLS)
		.map(|n| set(MEMBER, &format!("{n:04}"), 1))
		.collect();

	let index = version_rows(room_id, At::Chain(22), &changes)
		.find_map(|put| match put {
			| Put::Index(index) => Some(index),
			| _ => None,
		})
		.expect("a chain version writes an index row");

	assert!(index.value.is_empty(), "past the cell cap the index row is dense");
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "stored order")]
fn unsorted_changes_are_a_defect() {
	let changes = [set(MEMBER, "b", 1), set(MEMBER, "a", 2)];

	version_rows(room_id!("!r:x"), At::Chain(1), &changes).for_each(drop);
}

#[test]
fn current_rows_name_the_version_then_each_cell() {
	let room_id = room_id!("!r:x");
	let state: [(TypeStateKey, ShortEventId); 2] =
		[(("ta".into(), "a".into()), 3), (("t".into(), "".into()), 1)];

	let cells = state
		.iter()
		.map(|(cell, event)| (cell, Some(*event)));

	let rows: Vec<_> = current_rows(room_id, 77, cells)
		.map(current_row)
		.collect();

	let version = ("version", b"!r:x\xFF".to_vec(), 77);
	let expected = [
		version.clone(),
		("cell", b"!r:x\xFFta\xFFa".to_vec(), 3),
		("cell", b"!r:x\xFFt\xFF".to_vec(), 1),
	];

	assert_eq!(rows, expected, "the version row, then each cell keyed with no position");

	let alone: Vec<_> = current_rows(room_id, 77, [])
		.map(current_row)
		.collect();

	assert_eq!(alone, [version], "a state with no cell writes its version row alone");
}

fn current_row(current: Current) -> (&'static str, Vec<u8>, u64) {
	let (kind, Row { key, value }) = match current {
		| Current::Version(row) => ("version", row),
		| Current::Cell(row) => ("cell", row),
		| Current::Removed(key) => panic!("no cell is removed: {key:?}"),
	};

	(kind, key.to_vec(), u64::from_be_bytes(value))
}

#[test]
fn current_rows_mark_removed_cells() {
	let changes = [set("t", "aa", 2), unset("t", "a")];
	let cells = changes.iter().map(|(cell, event)| (cell, *event));
	let rows: Vec<_> = current_rows(room_id!("!r:x"), 77, cells).collect();
	let [Current::Version(_), Current::Cell(held), Current::Removed(removed)] = rows.as_slice()
	else {
		panic!("a version row, the present cell and the removed one: {rows:?}");
	};

	assert_eq!(**removed, *b"!r:x\xFFt\xFFa", "the removed cell goes by its key");
	assert_eq!(*held.key, *b"!r:x\xFFt\xFFaa", "the present cell is written");
}

#[tokio::test]
async fn staged_rows_read_as_the_oracle() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let histories = [
		Oracle::random(room_id!("!w:x"), 1001, 21, 160),
		Oracle::random(room_id!("!w:x.y"), 1002, 22, 160),
	];

	for oracle in &histories {
		for handle in oracle.handles() {
			let Version { room_id, at } = version(oracle, handle);

			write_rows(services, &room_id, at, oracle.rows(handle));
		}
	}

	for oracle in &histories {
		assert_versions(manifold, oracle).await?;

		for (from, to) in sweep(oracle) {
			let message = format!("{}'s delta from {from} to {to}", oracle.room_id());

			assert_eq!(delta_of(manifold, from, to).await?, oracle.delta(from, to), "{message}");
		}

		for (group, tail) in oracle.tails() {
			let room_id = oracle.room_id();
			let key = serialize_key::<TailKey>((group, Interfix))?;
			let stored = manifold
				.db
				.shortstatehash_statemeta
				.get(&key)
				.await
				.present()?
				.map(|value| decode_tail(&value))
				.transpose()?;

			assert_eq!(stored, Some(tail), "{room_id}'s group {group} tail row");
		}
	}

	Ok(())
}
