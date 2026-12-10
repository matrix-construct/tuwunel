pub(crate) mod oracle;

use ruma::room_id;
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Map;
use tuwunel_matrix::StateKey;

use self::oracle::{Index, Oracle, TYPES, cell, set, unset};
use crate::test_utils::fixture;

const MEMBER: &str = TYPES[0];
const MEMBER_X: &str = TYPES[1];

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
