use std::collections::BTreeSet;

use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_database::{Interfix, serialize_key};

use super::{config, counts, found, main_key, put_meta, restore_meta, side_key, stored};
use crate::{
	integrity::manifold::{
		rows::{MAIN, SIDE},
		versions::META,
	},
	rooms::manifold::{
		key::encode_cell,
		meta::{Kind, encode_tail},
		tests::oracle::{Index, Oracle, cell},
	},
	test_utils::fixture,
};

#[tokio::test]
async fn a_clean_store_passes_every_row_check() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = stored(services, room_id!("!r:x"))?;
	let removing = oracle
		.handles()
		.any(|handle| sparse_chain(&oracle, handle) && removes_cell(&oracle, handle));

	assert!(removing, "the history holds a sparse version removing a cell");
	assert_eq!(
		counts(services).await,
		found([]),
		"a stored history holds no fault, the empty rows of its removals included",
	);

	Ok(())
}

#[tokio::test]
async fn rows_name_a_version_of_their_room_and_kind() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = stored(services, room_id!("!r:x"))?;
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

	services.db[SIDE].insert(&stray, encode_cell(Some(1)));
	assert_eq!(
		counts(services).await,
		found([("row-of-other-kind", 1)]),
		"a side row at a chain version's position is reported",
	);

	let filed = side_key(room_id, other, &topic, group)?;

	services.db[SIDE].remove(&stray);
	services.db[SIDE].insert(&filed, encode_cell(Some(1)));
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
	let oracle = stored(services, room_id!("!r:x"))?;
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
	let oracle = stored(services, room_id!("!r:x"))?;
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
	let oracle = stored(services, room_id!("!r:x"))?;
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

	Ok(())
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
