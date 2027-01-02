pub(crate) mod oracle;
pub(crate) mod property;
pub(crate) mod rows;
pub(crate) mod writer;

use std::collections::BTreeSet;

use futures::{Stream, StreamExt, TryStreamExt};
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_database::{Interfix, Map, serialize_key};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use self::{
	oracle::{Edit, Index, Oracle, TYPES, cell, set, unset},
	rows::store,
};
use super::{
	Service, Version,
	index::Changed,
	key::{IndexKey, MainKey, Position, SideKey},
	meta::{Kind, Meta, TailKey, decode_tail},
};
use crate::test_utils::fixture;

type CellRead<K> = Result<(K, ShortEventId)>;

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
async fn binds_each_map_by_its_name() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let db = &fixture.services.manifold.db;
	let maps: [&Map; 5] = [
		&db.roomcell_shorteventid,
		&db.roomcellposition_shorteventid,
		&db.roomgroupcellposition_shorteventid,
		&db.roomposition_changedcells,
		&db.shortstatehash_statemeta,
	];

	let names = maps.map(Map::name);

	let expected = [
		"roomcell_shorteventid",
		"roomcellposition_shorteventid",
		"roomgroupcellposition_shorteventid",
		"roomposition_changedcells",
		"shortstatehash_statemeta",
	];

	assert_eq!(names, expected, "each field binds the map it is named for");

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

#[tokio::test]
async fn rows_land_under_their_keys() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let db = &manifold.db;
	let room_id = room_id!("!a:x");

	store(manifold, &stored_versions(room_id))?;

	let main: MainKey<'_> = (room_id, MEMBER, "a", Position(2));
	let value = db
		.roomcellposition_shorteventid
		.get(&serialize_key(main)?)
		.await?;

	assert_eq!(*value, [0, 0, 0, 0, 0, 0, 0, 1], "a chain row lands in the main map");

	let side: SideKey<'_> = (room_id, 8, MEMBER, "d", Position(8));
	let value = db
		.roomgroupcellposition_shorteventid
		.get(&serialize_key(side)?)
		.await?;

	assert_eq!(*value, [0, 0, 0, 0, 0, 0, 0, 13], "a side row lands in its group");

	let kind = Kind::Side { group: 8, anchor: 2 };
	let meta = db
		.shortstatehash_statemeta
		.get(&8_u64.to_be_bytes())
		.await?;

	assert_eq!(Meta::decode(&meta)?, Meta { room_id, kind }, "a side version's meta row");

	let meta = db
		.shortstatehash_statemeta
		.get(&2_u64.to_be_bytes())
		.await?;

	assert_eq!(Meta::decode(&meta)?.kind, Kind::Chain, "a chain version's meta row");

	let index: IndexKey<'_> = (room_id, Position(2));
	let value = db
		.roomposition_changedcells
		.get(&serialize_key(index)?)
		.await?;

	let Changed::Sparse(cells) = Changed::decode(&value)? else {
		panic!("a chain version's index row is sparse");
	};

	let cells: Vec<_> = cells.collect::<Result<_>>()?;

	assert_eq!(
		cells,
		[(MEMBER, "a"), (MEMBER, "b")],
		"a sparse index row names the rows' cells"
	);

	let index: IndexKey<'_> = (room_id, Position(14));
	let value = db
		.roomposition_changedcells
		.get(&serialize_key(index)?)
		.await?;

	assert!(value.is_empty(), "a dense index row is empty");

	for (group, tail) in [(4, 10), (8, 12)] {
		let key: TailKey = (group, Interfix);
		let value = db
			.shortstatehash_statemeta
			.get(&serialize_key(key)?)
			.await?;

		assert_eq!(decode_tail(&value)?, tail, "group {group}'s tail row");
	}

	let key: TailKey = (16, Interfix);
	let missing = db
		.shortstatehash_statemeta
		.get(&serialize_key(key)?)
		.await;

	assert!(
		missing.is_err_and(|error| error.is_not_found()),
		"a one-version group has no tail row",
	);

	Ok(())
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

/// Builds the side versions, then a dense chain version at 14 and a
/// one-version group over it.
///
/// The store test reads every kind of row from it: main, side, sparse and dense
/// index, meta, and tail rows present and absent.
fn stored_versions(room_id: &RoomId) -> Oracle {
	let mut oracle = side_versions(room_id);

	oracle.dense(14, &[set(MEMBER, "a", 15)]);
	oracle.side(16, 14, &[set(MEMBER, "f", 16)]);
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

/// Collects a stream's items, each error as a `None` in its place.
///
/// A not-found error panics: damage must never read as an absence.
pub(crate) async fn collected<T>(items: impl Stream<Item = Result<T>>) -> Vec<Option<T>> {
	items.map(damage_checked).collect().await
}

/// Returns a read's value, or `None` for its error.
///
/// A not-found error panics: damage must never read as an absence.
pub(crate) fn damage_checked<T>(item: Result<T>) -> Option<T> {
	item.inspect_err(|error| {
		assert!(!error.is_not_found(), "damage reads as an error, never an absence: {error}");
	})
	.ok()
}

/// Reads a version's full state, each type's cells and each of `cells`,
/// comparing every read with the oracle.
///
/// The full-state and type reads cover every cell; `cells` names the point
/// reads, set or not at the version.
pub(crate) async fn reads_match<'c, Cells>(
	manifold: &Service,
	oracle: &Oracle,
	handle: u64,
	cells: Cells,
) -> Result
where
	Cells: IntoIterator<Item = (&'c str, &'c str)>,
{
	let room_id = oracle.room_id();
	let full: Vec<_> = full_at(manifold, handle)
		.await?
		.try_collect()
		.await?;

	assert_eq!(full, oracle.full(handle), "{room_id}'s full state at {handle}");

	for kind in TYPES {
		let of_type: Vec<_> = type_at(manifold, handle, kind)
			.await?
			.try_collect()
			.await?;

		assert_eq!(of_type, oracle.of_type(handle, kind), "{room_id}'s {kind} cells at {handle}");
	}

	let version = version_of(manifold, handle).await?;

	for (kind, state_key) in cells {
		let read = manifold
			.version_get(&version, &StateEventType::from(kind), state_key)
			.await?;

		let expected = oracle.get(handle, kind, state_key);

		assert_eq!(read, expected, "{room_id} reads {kind} {state_key:?} at {handle}");
	}

	Ok(())
}

/// Returns a full-state read of a stored handle.
///
/// The read outlives the version resolved here.
async fn full_at(
	manifold: &Service,
	handle: u64,
) -> Result<impl Stream<Item = CellRead<TypeStateKey>> + Send + '_> {
	let version = version_of(manifold, handle).await?;

	Ok(manifold.version_full(&version))
}

/// Returns a type read of a stored handle.
///
/// The read outlives the version and type created here.
pub(crate) async fn type_at<'a>(
	manifold: &'a Service,
	handle: u64,
	kind: &str,
) -> Result<impl Stream<Item = CellRead<StateKey>> + Send + 'a> {
	let version = version_of(manifold, handle).await?;
	let event_type = StateEventType::from(kind);

	Ok(manifold.version_type(&version, &event_type))
}

/// Reads the delta between two stored handles.
///
/// Each delta carries the cell's value at `to`, `None` where it is absent
/// there.
pub(crate) async fn delta_of(manifold: &Service, from: u64, to: u64) -> Result<Vec<Edit>> {
	let from = version_of(manifold, from).await?;
	let to = version_of(manifold, to).await?;

	manifold.delta(&from, &to).try_collect().await
}

/// Lists the pairs of handles a random history is read at.
///
/// They are every pair among every seventh handle, and each handle with its
/// predecessor both ways.
pub(crate) fn sweep(oracle: &Oracle) -> impl Iterator<Item = (u64, u64)> + '_ {
	let sevenths = oracle.handles().step_by(7).collect_vec();
	let neighbours = oracle
		.handles()
		.tuple_windows()
		.flat_map(|(a, b)| [(a, b), (b, a)]);

	oracle
		.handles()
		.step_by(7)
		.cartesian_product(sevenths)
		.chain(neighbours)
}

/// Resolves a stored handle.
///
/// A failed read or an undecodable meta row is the test's error.
///
/// # Panics
///
/// A handle with no meta row.
pub(crate) async fn version_of(manifold: &Service, handle: u64) -> Result<Version> {
	manifold
		.resolve(handle)
		.await
		.transpose()
		.expect("every stored handle has a meta row")
}
