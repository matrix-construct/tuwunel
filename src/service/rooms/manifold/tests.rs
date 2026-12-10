pub(crate) mod oracle;

use std::collections::BTreeSet;

use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Map;
use tuwunel_matrix::StateKey;

use self::oracle::{Edit, Index, Oracle, TYPES, cell, set, unset};
use super::meta::Kind;
use crate::test_utils::fixture;

const MEMBER: &str = TYPES[0];
const MEMBER_X: &str = TYPES[1];

/// The replay test sorts a random history's versions by how the oracle minted
/// them.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Shape {
	Chain,
	Dense,
	ZeroEntry,
	OneVersionGroup,
	ContinuedGroup,
	Continuation,
	Restated,
}

#[tokio::test]
async fn binds_its_four_maps() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let db = &fixture.services.manifold.db;
	let maps: [&Map; 4] = [
		&db.roomcellposition_shorteventid,
		&db.roomgroupcellposition_shorteventid,
		&db.roomposition_changedcells,
		&db.shortstatehash_statemeta,
	];

	let names = maps.map(Map::name);

	assert_eq!(
		names,
		[
			"roomcellposition_shorteventid",
			"roomgroupcellposition_shorteventid",
			"roomposition_changedcells",
			"shortstatehash_statemeta",
		],
		"each field binds the map it is named for",
	);

	Ok(())
}

#[test]
fn oracle_models_chain_versions() {
	let oracle = chain_versions();

	assert_eq!(
		oracle.rows(4),
		[unset(MEMBER, "a"), set(MEMBER, "c", 5)],
		"a version writes each changed cell once and no unchanged one",
	);

	assert_eq!(oracle.index(4), Index::Sparse, "a chain version's index row is sparse");
	assert!(oracle.rows(6).is_empty(), "a version with no edits writes no row");
	assert_eq!(oracle.index(8), Index::Dense, "a dense version's index row is dense");
	assert!(oracle.rows(10).is_empty(), "a cell set then restored writes no row");
	assert_eq!(
		oracle.full(2),
		[
			(cell(MEMBER_X, "a"), 3),
			(cell(MEMBER, "a"), 1),
			(cell(MEMBER, "b"), 2),
			(cell(MEMBER, ""), 4),
		],
		"full state is in stored order: a type after its extension, the empty state key last",
	);

	assert_eq!(
		oracle.of_type(4, MEMBER),
		[(StateKey::from("b"), 2), (StateKey::from("c"), 5), (StateKey::from(""), 4)],
		"a type's state keys are in stored order, a removed one gone",
	);

	assert_eq!(oracle.get(4, MEMBER, "a"), None, "a removed cell is absent");
	assert_eq!(oracle.chain_at(4), Some(4), "a version's own position reads it");
	assert_eq!(oracle.chain_at(5), Some(4), "a position between versions reads the older");
	assert_eq!(oracle.chain_at(1), None, "a position before every version reads none");
}

#[test]
fn oracle_models_side_versions() {
	let room_id = room_id!("!a:x");
	let oracle = side_versions(room_id);
	let side = |group, anchor| Kind::Side { group, anchor };

	assert_eq!(oracle.kind(4), side(4, 2), "a side version over a chain version starts a group");
	assert_eq!(oracle.kind(6), side(4, 2), "a side version over its group's tail continues it");
	assert_eq!(oracle.kind(8), side(8, 2), "a side version over an older one starts a group");
	assert_eq!(oracle.kind(10), side(4, 2), "a continuation moves the tail");
	assert_eq!(oracle.kind(12), side(8, 2), "a restating group continues like any other");
	assert_eq!(
		oracle.rows(8),
		[set(MEMBER, "b", 10), set(MEMBER, "d", 13)],
		"a restating group copies its parent's rows, not its group's newest",
	);

	assert!(oracle.tails().eq([(4, 10), (8, 12)]), "each continued group records its tail");
	assert_eq!(oracle.get(8, MEMBER, "b"), Some(10), "a restated cell reads its parent's value");
	assert_eq!(
		oracle.delta(2, 8),
		[set(MEMBER, "b", 10), set(MEMBER, "d", 13)],
		"a delta names each differing cell with its new value",
	);

	assert_eq!(
		oracle.delta(2, 10),
		[unset(MEMBER, "a"), set(MEMBER, "b", 12)],
		"a delta names a removed cell as absent",
	);

	let (aliased, handle) = with_side(side_versions(room_id), 14, 12, &[set(MEMBER, "e", 14)]);

	assert_eq!(handle, 12, "a side version changing nothing answers its parent");
	assert_eq!(aliased, oracle, "a side version changing nothing mints nothing");
}

#[test]
fn random_histories_replay() {
	let room_id = room_id!("!r:x");
	let history = Oracle::random(room_id, 1000, 1, 200);

	assert_eq!(history, Oracle::random(room_id, 1000, 1, 200), "a seed replays its history");
	assert_ne!(history, Oracle::random(room_id, 1000, 2, 200), "another seed draws another");

	let anchored_on_chain = history
		.handles()
		.filter_map(|handle| match history.kind(handle) {
			| Kind::Side { anchor, .. } => Some(anchor),
			| Kind::Chain => None,
		})
		.all(|anchor| history.kind(anchor).eq(&Kind::Chain));

	assert!(anchored_on_chain, "every side version anchors on a chain version");

	let shapes: BTreeSet<_> = history
		.handles()
		.map(|handle| shape(&history, handle))
		.collect();

	let wanted = BTreeSet::from([
		Shape::Chain,
		Shape::Dense,
		Shape::ZeroEntry,
		Shape::OneVersionGroup,
		Shape::Continuation,
		Shape::Restated,
	]);

	assert!(shapes.is_superset(&wanted), "the history holds every shape: {shapes:?}");
}

/// Builds five chain versions at 2 to 10.
///
/// The one at 6 changes nothing, the one at 8 is dense, and the one at 10 sets
/// a cell and restores it.
fn chain_versions() -> Oracle {
	let mut oracle = Oracle::new(room_id!("!a:x"));

	oracle.chain(2, &[
		set(MEMBER, "a", 1),
		set(MEMBER, "b", 2),
		set(MEMBER_X, "a", 3),
		set(MEMBER, "", 4),
	]);

	oracle.chain(4, &[unset(MEMBER, "a"), set(MEMBER, "c", 5), set(MEMBER, "b", 2)]);
	oracle.chain(6, &[]);
	oracle.dense(8, &[set(MEMBER, "a", 6)]);
	oracle.chain(10, &[set(MEMBER, "b", 7), set(MEMBER, "b", 2)]);
	oracle
}

/// Builds a chain version at 2 and two side groups anchored on it.
///
/// Group 4 is continued twice; group 8 restates group 4 up to version 4, then
/// is continued once.
fn side_versions(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(2, &[set(MEMBER, "a", 1), set(MEMBER, "b", 2)]);
	oracle.side(4, 2, &[set(MEMBER, "b", 10)]);
	oracle.side(6, 4, &[set(MEMBER, "b", 12)]);
	oracle.side(8, 4, &[set(MEMBER, "d", 13)]);
	oracle.side(10, 6, &[unset(MEMBER, "a")]);
	oracle.side(12, 8, &[set(MEMBER, "e", 14)]);
	oracle
}

fn with_side(mut oracle: Oracle, position: u64, parent: u64, edits: &[Edit]) -> (Oracle, u64) {
	let handle = oracle.side(position, parent, edits);

	(oracle, handle)
}

fn shape(oracle: &Oracle, handle: u64) -> Shape {
	let over_side = oracle
		.parent(handle)
		.is_some_and(|parent| oracle.kind(parent).ne(&Kind::Chain));

	let continued = |group| oracle.tails().any(|(of, _)| of == group);

	match oracle.kind(handle) {
		| Kind::Chain if oracle.index(handle) == Index::Dense => Shape::Dense,
		| Kind::Chain if oracle.rows(handle).is_empty() => Shape::ZeroEntry,
		| Kind::Chain => Shape::Chain,
		| Kind::Side { group, .. } if group != handle => Shape::Continuation,
		| Kind::Side { .. } if over_side => Shape::Restated,
		| Kind::Side { group, .. } if continued(group) => Shape::ContinuedGroup,
		| Kind::Side { .. } => Shape::OneVersionGroup,
	}
}
