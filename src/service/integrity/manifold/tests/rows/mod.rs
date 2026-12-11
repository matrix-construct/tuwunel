use std::collections::BTreeSet;

use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::TypeStateKey;

use super::{
	config, counts, found, history, index_key, index_value, main_key, point, put_meta,
	restore_meta, side_key, store_event,
};
use crate::{
	Services,
	integrity::manifold::{
		rows::{INDEX, MAIN, POINTER, SIDE},
		versions::META,
	},
	rooms::manifold::{
		key::encode_cell,
		meta::{Kind, encode_tail},
		tests::oracle::{Index, Oracle, cell},
	},
	test_utils::fixture,
};

// The stray topic rows' event, above every event the oracle draws.
const TOPIC: u64 = 100_000;

#[tokio::test]
async fn a_clean_store_passes_every_row_check() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let removing = oracle
		.handles()
		.any(|handle| sparse_chain(&oracle, handle) && removes_cell(&oracle, handle));

	assert!(removing, "the history holds a sparse version removing a cell");
	assert_eq!(
		counts(services).await,
		found([]),
		"a stored, pointed history holds no fault, the empty rows of its removals included",
	);

	Ok(())
}

#[tokio::test]
async fn index_entries_and_chain_rows_agree() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let dense = oracle
		.handles()
		.find(|&handle| {
			oracle.index(handle) == Index::Dense && oracle.kind(handle) == Kind::Chain
		})
		.expect("the history holds a dense version");

	let topic = cell("m.room.topic", "");

	services.db[MAIN].insert(&main_key(room_id, &topic, dense)?, encode_cell(Some(TOPIC)));
	assert_eq!(counts(services).await, found([]), "a dense index row names any number of rows");

	let version = oracle
		.handles()
		.find(|&handle| {
			sparse_chain(&oracle, handle)
				&& oracle.rows(handle).len() >= 2
				&& !removes_cell(&oracle, handle)
		})
		.expect("the history holds a sparse version setting two cells or more");

	let rows = oracle.rows(version);
	let (named, event) = &rows[0];
	let key = main_key(room_id, named, version)?;

	services.db[MAIN].remove(&key);
	assert_eq!(
		counts(services).await,
		found([("index-entry-without-row", 1)]),
		"a cell the index row names with no row is reported once",
	);

	services.db[MAIN].insert(&key, encode_cell(*event));
	services.db[MAIN].insert(&main_key(room_id, &topic, version)?, encode_cell(Some(TOPIC)));
	assert_eq!(
		counts(services).await,
		found([("rows-without-index", 1)]),
		"a row of a cell the index row does not name is reported",
	);

	let cells = rows.iter().map(|(cell, _)| cell);

	services.db[INDEX].insert(&index_key(room_id, version)?, index_value(cells.chain([named])));
	assert_eq!(
		counts(services).await,
		found([("rows-without-index", 1)]),
		"a cell the index row names twice counts once",
	);

	let removing = oracle
		.handles()
		.find(|&handle| sparse_chain(&oracle, handle) && removes_cell(&oracle, handle))
		.expect("the history holds a sparse version removing a cell");

	services.db[MAIN].insert(&main_key(room_id, &topic, removing)?, encode_cell(Some(TOPIC)));
	assert_eq!(
		counts(services).await,
		found([("rows-without-index", 2)]),
		"a row the index row does not name is reported at a version removing a cell, its \
		 removal's empty row counted",
	);

	let absent: Vec<TypeStateKey> = (0..9)
		.map(|key| cell("m.room.topic", &format!("n{key}")))
		.collect();

	let cells = rows.iter().map(|(cell, _)| cell);

	services.db[INDEX]
		.insert(&index_key(room_id, version)?, index_value(cells.chain([&topic]).chain(&absent)));

	assert_eq!(
		counts(services).await,
		found([("index-entry-without-row", 9), ("rows-without-index", 1)]),
		"every cell an index row names without a chain row is counted, past the run's sample \
		 limit",
	);

	Ok(())
}

#[tokio::test]
async fn a_lost_index_row_is_reported() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let newest = oracle.chain_at(u64::MAX);
	let older_sparse = |handle: u64| sparse_chain(&oracle, handle) && Some(handle) != newest;

	let older = oracle
		.handles()
		.find(|&handle| older_sparse(handle) && !oracle.rows(handle).is_empty())
		.expect("the history holds an older sparse version with rows");

	let key = index_key(room_id, older)?;

	services.db[INDEX].remove(&key);
	assert_eq!(
		counts(services).await,
		found([("rows-without-index", 1), ("version-without-index", 1)]),
		"a lost index row leaves its rows unnamed and its version unindexed",
	);

	let cells = oracle.rows(older).iter().map(|(cell, _)| cell);

	services.db[INDEX].insert(&key, index_value(cells));

	let empty = oracle
		.handles()
		.find(|&handle| older_sparse(handle) && oracle.rows(handle).is_empty())
		.expect("the history holds an older zero-entry version");

	services.db[INDEX].remove(&index_key(room_id, empty)?);
	assert_eq!(
		counts(services).await,
		found([("version-without-index", 1)]),
		"a zero-entry version's lost index row leaves only its version unindexed",
	);

	Ok(())
}

#[tokio::test]
async fn rows_name_a_version_of_their_room_and_kind() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let anchors: BTreeSet<u64> = oracle
		.handles()
		.filter_map(|handle| match oracle.kind(handle) {
			| Kind::Side { anchor, .. } => Some(anchor),
			| Kind::Chain => None,
		})
		.collect();

	let version = oracle
		.handles()
		.find(|&handle| {
			oracle.kind(handle) == Kind::Chain
				&& !anchors.contains(&handle)
				&& !oracle.rows(handle).is_empty()
		})
		.expect("the history holds a chain version with rows that no group anchors on");

	let rows = u64::try_from(oracle.rows(version).len())?;

	services.db[META].remove(&version.to_be_bytes());
	assert_eq!(
		counts(services).await,
		found([("row-without-version", rows.saturating_add(1))]),
		"every chain row and the index row of a version with no meta row are reported",
	);

	restore_meta(services, &oracle, version);
	put_meta(services, version, room_id!("!other:x"), Kind::Chain);
	assert_eq!(
		counts(services).await,
		found([("row-in-other-room", rows.saturating_add(1)), ("version-without-index", 1)]),
		"every chain row and the index row of a version in another room are reported, and the \
		 version has no index row of its own room",
	);

	restore_meta(services, &oracle, version);

	let ((group, tail), (other, _)) = oracle
		.tails()
		.take(2)
		.collect_tuple()
		.expect("the history continues two groups");

	let Kind::Side { anchor, .. } = oracle.kind(group) else {
		panic!("a group's first version is a side version");
	};

	let topic = cell("m.room.topic", "");
	let stray = side_key(room_id, group, &topic, anchor)?;

	services.db[SIDE].insert(&stray, encode_cell(Some(TOPIC)));
	assert_eq!(
		counts(services).await,
		found([("row-of-other-kind", 1)]),
		"a side row at a chain version's position is reported",
	);

	let filed = side_key(room_id, other, &topic, group)?;

	services.db[SIDE].remove(&stray);
	services.db[SIDE].insert(&filed, encode_cell(Some(TOPIC)));
	assert_eq!(
		counts(services).await,
		found([("row-of-other-kind", 1)]),
		"a side row filed under another group than its version's is reported",
	);

	let tail_rows = u64::try_from(oracle.rows(tail).len())?;

	services.db[SIDE].remove(&filed);
	services.db[META].remove(&tail.to_be_bytes());
	assert_eq!(
		counts(services).await,
		found([("row-without-version", tail_rows)]),
		"a group's tail version with no meta row reports its rows, which still hold the group's \
		 tail",
	);

	Ok(())
}

#[tokio::test]
async fn a_group_named_only_by_its_later_versions_is_tailed() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let (group, _) = oracle
		.tails()
		.next()
		.expect("the history continues a group");

	let in_group = |&handle: &u64| matches!(oracle.kind(handle), Kind::Side { group: of, .. } if of == group);

	let later = oracle
		.handles()
		.filter(in_group)
		.filter(|&handle| handle != group)
		.count();

	let row_keys = |handle: u64| {
		oracle
			.rows(handle)
			.iter()
			.map(move |(cell, _)| side_key(room_id, group, cell, handle))
	};

	oracle
		.handles()
		.filter(in_group)
		.flat_map(row_keys)
		.try_for_each(|key| key.map(|key| services.db[SIDE].remove(&key)))?;

	let expected = found([
		("group-disagrees", u64::try_from(later)?),
		("tail-mismatch", 1),
		("tail-without-group", 1),
	]);

	services.db[META].remove(&group.to_be_bytes());
	assert_eq!(
		counts(services).await,
		expected,
		"a group whose first version and rows are lost is still tailed through its later \
		 versions",
	);

	Ok(())
}

#[tokio::test]
async fn a_lost_tail_row_is_reported_past_a_malformed_tail_key() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let (group, tail) = oracle
		.tails()
		.next()
		.expect("the history continues a group");

	services.db[META].remove(&serialize_key((group, Interfix))?);
	assert_eq!(
		counts(services).await,
		found([("tail-mismatch", 1)]),
		"a group whose tail row is lost reads its own id as its tail",
	);

	let wrong_separator: Vec<u8> = group
		.to_be_bytes()
		.into_iter()
		.chain([0x00])
		.collect();

	services.db[META].insert(&wrong_separator, encode_tail(tail));
	assert_eq!(
		counts(services).await,
		found([("tail-mismatch", 1), ("undecodable-row", 1)]),
		"a nine-byte key not ending in the separator is no tail row, and hides no loss",
	);

	Ok(())
}

#[tokio::test]
async fn undecodable_keys_are_reported() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let room_len = room_id.as_bytes().len();
	let version = oracle
		.handles()
		.find(|&handle| oracle.kind(handle) == Kind::Chain && !oracle.rows(handle).is_empty())
		.expect("the history holds a chain version with rows");

	let (named, event) = &oracle.rows(version)[0];
	let row = encode_cell(*event);
	let key = main_key(room_id, named, version)?;
	let cut = key
		.split_last()
		.map(|(_, cut)| cut)
		.expect("a key is not empty");

	services.db[MAIN].insert(&replaced(&key, key.len().saturating_sub(9), 0x00), &row);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a main key with no separator before its position does not decode",
	);

	services.db[MAIN].insert(cut, &row);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 2)]),
		"a main key cut inside its position does not decode",
	);

	services.db[MAIN].insert(&extended(&key, 0xFF), &row);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 3)]),
		"a main key with a trailing separator does not decode",
	);

	services.db[MAIN].insert(&extended(&key, 0x01), &row);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 4)]),
		"a main key a byte too long does not decode",
	);

	let (group, _) = oracle
		.tails()
		.next()
		.expect("the history continues a group");

	let (named, event) = &oracle.rows(group)[0];
	let row = encode_cell(*event);
	let key = side_key(room_id, group, named, group)?;

	services.db[SIDE].insert(&replaced(&key, room_len.saturating_add(9), 0x00), &row);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 5)]),
		"a side key with no separator after its group does not decode",
	);

	services.db[SIDE].insert(&extended(&key, 0x01), &row);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 6)]),
		"a side key a byte too long does not decode",
	);

	let key = index_key(room_id, version)?;
	let value = index_value(oracle.rows(version).iter().map(|(cell, _)| cell));

	services.db[INDEX].insert(&extended(&key, 0x01), &value);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 7)]),
		"an index key a byte too long does not decode",
	);

	services.db[INDEX].insert(&replaced(&key, room_len, 0x00), &value);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 8)]),
		"an index key with no separator after its room does not decode",
	);

	Ok(())
}

#[tokio::test]
async fn undecodable_values_are_reported() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let (first, second) = oracle
		.handles()
		.filter(|&handle| {
			oracle.kind(handle) == Kind::Chain
				&& oracle.index(handle) == Index::Sparse
				&& !oracle.rows(handle).is_empty()
		})
		.take(2)
		.collect_tuple()
		.expect("the history holds two sparse versions with rows");

	let (named, _) = &oracle.rows(first)[0];

	services.db[MAIN].insert(&main_key(room_id, named, first)?, [0x01; 5]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 1)]),
		"a main value of neither none nor eight bytes reports once, its row still counted",
	);

	services.db[INDEX].insert(&index_key(room_id, second)?, [0x01]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 2)]),
		"an untagged index value reports once, its rows not counted against it",
	);

	services.db[POINTER].insert(room_id.as_bytes(), [0x01; 7]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 3)]),
		"a short pointer reports once, no room read through it",
	);

	Ok(())
}

#[tokio::test]
async fn the_pointer_names_the_newest_chain_version() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = pointed(services)?;
	let room_id = oracle.room_id();
	let pointer_key = room_id.as_bytes();
	let newest = oracle
		.chain_at(u64::MAX)
		.expect("the history holds a chain version");

	let older = oracle
		.chain_at(newest.saturating_sub(1))
		.expect("the history holds two chain versions");

	assert_eq!(
		counts(services).await,
		found([]),
		"a pointer at the newest chain version is not reported",
	);

	let top = oracle
		.handles()
		.last()
		.expect("the history holds a version")
		.saturating_add(2);

	let index = index_key(room_id, top)?;

	put_meta(services, top, room_id, Kind::Chain);
	services.db[INDEX].insert(&index, index_value(Vec::<&TypeStateKey>::new()));
	services.db[POINTER].insert(pointer_key, top.to_be_bytes());
	assert_eq!(
		counts(services).await,
		found([]),
		"a pointer at a newest version that changed no cell is not reported",
	);

	services.db[META].remove(&top.to_be_bytes());
	assert_eq!(
		counts(services).await,
		found([("row-without-version", 1)]),
		"a pointer at a newest version whose meta row is lost still names its newest index row",
	);

	services.db[INDEX].remove(&index);
	services.db[POINTER].insert(pointer_key, older.to_be_bytes());
	assert_eq!(
		counts(services).await,
		found([("pointer-not-newest", 1)]),
		"a pointer at an older chain version is reported",
	);

	let empty = room_id!("!empty:x").as_bytes();

	point(services, &oracle);
	services.db[POINTER].insert(empty, older.to_be_bytes());
	assert_eq!(
		counts(services).await,
		found([("pointer-not-newest", 1)]),
		"a pointer of a room with no rows is reported",
	);

	services.db[POINTER].remove(empty);
	services.db[POINTER].remove(pointer_key);
	assert_eq!(
		counts(services).await,
		found([]),
		"a room with rows and no pointer is not reported"
	);

	Ok(())
}

fn pointed(services: &Services) -> Result<Oracle> {
	let oracle = history(services, room_id!("!r:x"))?;

	store_event(services, TOPIC, oracle.room_id(), "m.room.topic", Some(""));
	Ok(oracle)
}

fn extended(key: &[u8], byte: u8) -> Vec<u8> { key.iter().copied().chain([byte]).collect() }

fn replaced(key: &[u8], at: usize, byte: u8) -> Vec<u8> {
	key.iter()
		.enumerate()
		.map(|(index, &old)| if index == at { byte } else { old })
		.collect()
}

fn sparse_chain(oracle: &Oracle, handle: u64) -> bool {
	oracle.kind(handle) == Kind::Chain && oracle.index(handle) == Index::Sparse
}

fn removes_cell(oracle: &Oracle, handle: u64) -> bool {
	oracle
		.rows(handle)
		.iter()
		.any(|(_, event)| event.is_none())
}
