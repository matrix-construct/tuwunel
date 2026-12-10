use std::iter::once;

use ruma::room_id;
use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_database::{Interfix, serialize_key};

use super::{config, counts, found, put_meta, restore_meta, stored};
use crate::{
	integrity::manifold::versions::META,
	rooms::manifold::meta::{Kind, encode_tail},
	test_utils::fixture,
};

#[tokio::test]
async fn a_clean_store_has_no_version_finding() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	stored(services, room_id!("!v:x"))?;
	assert_eq!(counts(services).await, found([]), "a stored history holds no fault");

	Ok(())
}

#[tokio::test]
async fn a_member_disagreeing_with_its_group_is_reported() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = stored(services, room_id!("!v:x"))?;
	let (group, member) = oracle
		.tails()
		.next()
		.expect("the history continues a group");

	let Kind::Side { anchor, .. } = oracle.kind(member) else {
		panic!("a group's tail is a side version");
	};

	let other = oracle
		.handles()
		.find(|&handle| oracle.kind(handle) == Kind::Chain && handle != anchor)
		.expect("the history holds a second chain version");

	put_meta(services, member, oracle.room_id(), Kind::Side { group, anchor: other });
	assert_eq!(
		counts(services).await,
		found([("group-disagrees", 1)]),
		"a member over another anchor disagrees with its group",
	);

	restore_meta(services, &oracle, member);

	let rows = u64::try_from(oracle.rows(member).len())?;

	put_meta(services, member, room_id!("!other:x"), oracle.kind(member));
	assert_eq!(
		counts(services).await,
		found([("group-disagrees", 1), ("row-in-other-room", rows)]),
		"a member in another room disagrees with its group, and its rows with it",
	);

	Ok(())
}

#[tokio::test]
async fn a_group_over_no_chain_version_is_reported() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = stored(services, room_id!("!v:x"))?;
	let room_id = oracle.room_id();
	let is_uncontinued = |handle: u64| {
		oracle
			.tails()
			.all(|(continued, _)| continued != handle)
	};

	let is_single_version_group = |&handle: &u64| {
		matches!(oracle.kind(handle), Kind::Side { group, .. } if group == handle)
			&& is_uncontinued(handle)
	};

	let group = oracle
		.handles()
		.find(is_single_version_group)
		.expect("the history holds a one-version group");

	let side = oracle
		.handles()
		.find(|&handle| handle < group && oracle.kind(handle) != Kind::Chain)
		.expect("the history holds a side version below the group");

	put_meta(services, group, room_id, Kind::Side { group, anchor: side });
	assert_eq!(
		counts(services).await,
		found([("anchor-not-chain", 1)]),
		"a group anchored on a side version overlays no chain version",
	);

	restore_meta(services, &oracle, group);

	let above = oracle
		.handles()
		.find(|&handle| handle > group && oracle.kind(handle) == Kind::Chain)
		.expect("the history holds a chain version above the group");

	put_meta(services, group, room_id, Kind::Side { group, anchor: above });
	assert_eq!(
		counts(services).await,
		found([("anchor-not-chain", 1)]),
		"a group anchored above itself overlays no chain version below it",
	);

	Ok(())
}

#[tokio::test]
async fn a_tail_row_of_no_group_is_reported() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	stored(services, room_id!("!v:x"))?;
	services.db[META].insert(&serialize_key((9_999_u64, Interfix))?, encode_tail(10_001));
	assert_eq!(
		counts(services).await,
		found([("tail-without-group", 1)]),
		"a tail row for an id no side version starts is reported",
	);

	Ok(())
}

#[tokio::test]
async fn undecodable_meta_rows_are_reported_once() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let oracle = stored(services, room_id!("!v:x"))?;
	let ((group, tail), (other, _)) = oracle
		.tails()
		.take(2)
		.collect_tuple()
		.expect("the history continues two groups");

	let Kind::Side { anchor, .. } = oracle.kind(group) else {
		panic!("a group's first version is a side version");
	};

	let retagged: Vec<u8> = once(0x02)
		.chain(oracle.room_id().as_bytes().iter().copied())
		.collect();

	let wrong_separator: Vec<u8> = group
		.to_be_bytes()
		.into_iter()
		.chain([0x00])
		.collect();

	services.db[META].insert(&anchor.to_be_bytes(), retagged);
	services.db[META].insert(&[0x01; 7], encode_tail(tail));
	services.db[META].insert(&wrong_separator, encode_tail(tail));
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 3)]),
		"a retagged anchor, a short key and a nine-byte key not ending in the separator each \
		 report once, the group over the anchor skipped",
	);

	services.db[META].insert(&other.to_be_bytes(), [0x02]);
	assert_eq!(
		counts(services).await,
		found([("undecodable-row", 4)]),
		"an undecodable first version reports once, never through its members or its tail",
	);

	Ok(())
}
