use futures::TryStreamExt;
use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_database::serialize_key;
use tuwunel_matrix::ShortEventId;

use super::{Anchors, Cost, Delta, Group, Pair, Row, Scanned, differences, pair_row};
use crate::{
	rooms::manifold::{
		At, Service, Version,
		key::{IndexKey, MainKey, Position, SideKey},
		meta::Kind,
		tests::{
			collected,
			oracle::{Index, Oracle, TYPES, cell, set, unset},
			rows::store,
			version_of,
		},
	},
	test_utils::fixture,
};

// One `differences` case; its flag tells whether `from` is the higher anchor.
type Case = (Vec<Pair>, (Group, Group), bool, Vec<Delta>, &'static str);

// A delta read from one handle to another; its deltas carry `to`'s values.
type HandleCase = (u64, u64, Vec<Delta>, &'static str);

const MEMBER: &str = TYPES[0];

// A budget no retuning reaches, so the walk is never cut short.
const UNBOUNDED: usize = usize::MAX >> 1;

#[test]
fn differences_overlay_groups_on_anchor_values() {
	let none = || (Group::new(), Group::new());
	let cases: [Case; 11] = [
		(vec![pair("a", 1, 2)], none(), true, vec![set(MEMBER, "a", 2)], "a changed pair"),
		(vec![pair("a", 1, 1)], none(), true, vec![], "an unchanged pair"),
		(
			vec![pair("a", 1, 1)],
			(vec![unset(MEMBER, "a")], vec![]),
			true,
			vec![set(MEMBER, "a", 1)],
			"from's group hides a cell both anchors hold",
		),
		(
			vec![pair("a", 1, 1)],
			(vec![], vec![unset(MEMBER, "a")]),
			true,
			vec![unset(MEMBER, "a")],
			"to's group hides a cell both anchors hold",
		),
		(
			vec![pair("a", 1, 2)],
			(vec![set(MEMBER, "a", 5)], vec![set(MEMBER, "a", 5)]),
			true,
			vec![],
			"equal group entries on both sides",
		),
		(
			vec![],
			(vec![set(MEMBER, "c", 3)], vec![]),
			true,
			vec![unset(MEMBER, "c")],
			"a cell only from's group holds",
		),
		(
			vec![],
			(vec![], vec![set(MEMBER, "c", 3)]),
			true,
			vec![set(MEMBER, "c", 3)],
			"a cell only to's group holds",
		),
		(
			vec![],
			(vec![set(MEMBER, "c", 3)], vec![set(MEMBER, "c", 4)]),
			true,
			vec![set(MEMBER, "c", 4)],
			"a cell both groups hold with different values",
		),
		(
			vec![pair("a", 1, 2)],
			none(),
			false,
			vec![set(MEMBER, "a", 1)],
			"from at the lower anchor",
		),
		(
			vec![pair("a", 1, 2)],
			(vec![set(MEMBER, "a", 2)], vec![]),
			true,
			vec![],
			"equal content behind unequal anchor values",
		),
		(
			vec![pair("aa", 1, 2), pair("a", 3, 3), pair("", 4, 4)],
			(vec![unset(MEMBER, "a")], vec![set(MEMBER, "", 9)]),
			true,
			vec![set(MEMBER, "aa", 2), set(MEMBER, "a", 3), set(MEMBER, "", 9)],
			"groups merge with the pairs in stored order",
		),
	];

	for (pairs, groups, from_is_hi, expected, message) in cases {
		let deltas: Vec<_> = differences(pairs, groups, from_is_hi).collect();

		assert_eq!(deltas, expected, "{message}");
	}
}

#[test]
fn pairs_take_each_runs_rows() {
	let to = vec![set(MEMBER, "aa", 9), set(MEMBER, "e", 9), set(MEMBER, "", 9)];
	let groups = (vec![unset(MEMBER, "c")], to);

	let rows = [
		row("aa", 14, Some(1)),
		row("aa", 8, Some(2)),
		row("a", 12, Some(3)),
		row("b", 9, Some(4)),
		row("c", 9, Some(5)),
		row("d", 12, None),
		row("d", 6, Some(6)),
		row("e", 9, Some(7)),
		row("", 7, Some(8)),
	];

	let pairs = rows
		.into_iter()
		.fold(Scanned::default(), |scanned, row| pair_row(scanned, row, 10, &groups))
		.pairs;

	let expected = [
		(cell(MEMBER, "aa"), Some(1), Some(2)),
		(cell(MEMBER, "a"), Some(3), None),
		(cell(MEMBER, "c"), Some(5), Some(5)),
		(cell(MEMBER, "d"), None, Some(6)),
		(cell(MEMBER, "e"), Some(7), Some(7)),
		(cell(MEMBER, ""), Some(8), Some(8)),
	];

	assert_eq!(
		pairs, expected,
		"a run's second row answers its lower anchor, a cell with no row in the span is kept \
		 only when a group holds it, and a removal in the span is a value",
	);
}

#[tokio::test]
async fn scanned_deltas_match_the_oracle() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let (fixed, histories) = stored(manifold)?;

	for (from, to, expected, message) in expected_deltas() {
		assert_eq!(fixed.delta(from, to), expected, "the oracle: {message}");
		assert_eq!(scan_of(manifold, from, to).await?, expected, "{message}");
	}

	let other = version_of(manifold, 1001).await?;
	let version = version_of(manifold, 3000).await?;

	assert_eq!(
		collected(manifold.delta_scan(&other, &version)).await,
		[None],
		"versions of two rooms are an error",
	);

	for oracle in &histories {
		for (from, to) in sweep(oracle) {
			let message = format!("{}'s delta from {from} to {to}", oracle.room_id());

			assert_eq!(scan_of(manifold, from, to).await?, oracle.delta(from, to), "{message}");
		}
	}

	damage_group(manifold, fixed.room_id())?;

	let damaged = version_of(manifold, 3004).await?;
	let sibling = version_of(manifold, 3002).await?;

	assert!(
		collected(manifold.delta_scan(&damaged, &damaged))
			.await
			.is_empty(),
		"equal versions read nothing, so a damaged group is not seen",
	);

	assert_eq!(
		collected(manifold.delta_scan(&sibling, &damaged)).await,
		[None],
		"a group row that does not decode is an error",
	);

	let (first, changed) = damaged_chain(manifold, fixed.room_id()).await?;

	assert_eq!(
		collected(manifold.delta_scan(&first, &changed)).await,
		[None],
		"a chain row that does not decode is an error",
	);

	Ok(())
}

#[tokio::test]
async fn indexed_deltas_match_the_scan() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let (fixed, histories) = stored(manifold)?;

	for (from, to, expected, message) in expected_deltas() {
		assert_eq!(delta_of(manifold, from, to).await?, expected, "{message}");
		assert_eq!(scan_of(manifold, from, to).await?, expected, "the scan: {message}");
		indexed_unless_dense(manifold, &fixed, from, to).await?;
	}

	let other = version_of(manifold, 1001).await?;
	let version = version_of(manifold, 3000).await?;

	assert_eq!(
		collected(manifold.delta(&other, &version)).await,
		[None],
		"versions of two rooms are an error",
	);

	assert_eq!(
		costed(manifold, 3002, 3002, 0).await?,
		(Cost::default(), Vec::new()),
		"equal versions read nothing, at any budget",
	);

	for oracle in &histories {
		for (from, to) in sweep(oracle) {
			let message = format!("{}'s delta from {from} to {to}", oracle.room_id());
			let expected = oracle.delta(from, to);

			assert_eq!(delta_of(manifold, from, to).await?, expected, "{message}");
			assert_eq!(scan_of(manifold, from, to).await?, expected, "the scan: {message}");
			indexed_unless_dense(manifold, oracle, from, to).await?;
		}
	}

	damage_group(manifold, fixed.room_id())?;

	let damaged = version_of(manifold, 3004).await?;
	let sibling = version_of(manifold, 3002).await?;

	assert!(
		collected(manifold.delta(&damaged, &damaged))
			.await
			.is_empty(),
		"equal versions read nothing, so a damaged group is not seen",
	);

	assert_eq!(
		collected(manifold.delta(&sibling, &damaged)).await,
		[None],
		"a group row that does not decode is an error",
	);

	let (first, changed) = damaged_chain(manifold, fixed.room_id()).await?;

	assert_eq!(
		collected(manifold.delta(&first, &changed)).await,
		[None],
		"a chain row that does not decode is an error",
	);

	Ok(())
}

#[tokio::test]
async fn the_walk_falls_back_on_a_dense_row_or_its_budget() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!w:x");
	let oracle = walks(room_id);

	store(manifold, &oracle)?;

	// `None` skips the row count.
	let cases = [
		(4000, 4020, 20, false, Some(10), "ten one-entry rows fit a budget of twenty"),
		(4000, 4020, 19, true, Some(10), "and pass a budget of nineteen"),
		(4020, 4040, 10, false, Some(10), "ten zero-entry rows fit a budget of ten"),
		(4020, 4040, 9, true, Some(10), "and pass a budget of nine"),
		(4020, 4042, UNBOUNDED, true, Some(1), "the walk stops at its first dense row"),
		(4040, 4042, UNBOUNDED, true, Some(1), "a dense row in the span falls back"),
		(4044, 4046, 4, false, Some(0), "four group cells fit a budget of four"),
		(4044, 4046, 3, true, Some(0), "and pass a budget of three"),
		(4020, 4044, UNBOUNDED, false, None, "a chain version against a side version"),
		(4020, 4044, 12, true, None, "and the same pair past its budget"),
		(4020, 4044, 2, true, Some(0), "a group past the budget starts no walk"),
		(4042, 4048, 2, true, Some(1), "a row's entries stop once past the budget"),
	];

	for (from, to, budget, fallback, rows, message) in cases {
		let (cost, read) = costed(manifold, from, to, budget).await?;

		assert_eq!(read, oracle.delta(from, to), "{message}");
		assert_eq!(cost.fallback, fallback, "{message}: fallback");

		if let Some(rows) = rows {
			assert_eq!(cost.rows, rows, "{message}: rows visited");
		}
	}

	let (cost, _) = costed(manifold, 4000, 4020, 20).await?;

	assert_eq!(cost.charge, 20, "each row and each entry is charged once");
	assert_eq!(cost.span, 20, "the span is the distance between the anchors");

	let (cost, _) = costed(manifold, 4020, 4040, 10).await?;

	assert_eq!(cost.candidates, 0, "rows that change nothing name no candidate");

	let (cost, _) = costed(manifold, 4044, 4046, 4).await?;

	assert_eq!(cost.candidates, 3, "the groups' cells are the candidates, each once");
	assert_eq!(cost.span, 0, "two versions on one anchor have no span");

	let (cost, _) = costed(manifold, 4042, 4048, 2).await?;

	assert_eq!(cost.charge, 3, "the entry that passes the budget is the last decoded");

	let mut next_room = Oracle::new(room_id!("!x:x"));

	next_room.chain(5000, &[set(MEMBER, "a", 9)]);
	store(manifold, &next_room)?;

	let below = chain_version(room_id, 3999);
	let first = version_of(manifold, 4000).await?;
	let (cost, read) = manifold
		.delta_costed(&below, &first, UNBOUNDED)
		.await?;

	assert_eq!(
		(cost.rows, read.collect::<Vec<_>>()),
		(1, vec![set(MEMBER, "a", 1), set(MEMBER, "b", 2)]),
		"a walk below the room's first version stops at the room's last index row",
	);

	let damaged: IndexKey<'_> = (room_id, Position(4100));
	let dense = version_of(manifold, 4042).await?;
	let past = chain_version(room_id, 4100);
	let index = &manifold.db.roomposition_changedcells;

	index.insert(&serialize_key(damaged)?, [0x05_u8]);
	assert_eq!(
		collected(manifold.delta(&dense, &past)).await,
		[None],
		"an index row that does not decode is an error, not a dense row",
	);

	index.insert(&serialize_key(damaged)?, [0x00_u8, 0x05]);
	assert_eq!(
		collected(manifold.delta(&dense, &past)).await,
		[None],
		"an index entry that does not decode is an error",
	);

	Ok(())
}

async fn delta_of(manifold: &Service, from: u64, to: u64) -> Result<Vec<Delta>> {
	let from = version_of(manifold, from).await?;
	let to = version_of(manifold, to).await?;

	manifold.delta(&from, &to).try_collect().await
}

async fn scan_of(manifold: &Service, from: u64, to: u64) -> Result<Vec<Delta>> {
	let from = version_of(manifold, from).await?;
	let to = version_of(manifold, to).await?;

	manifold
		.delta_scan(&from, &to)
		.try_collect()
		.await
}

async fn costed(
	manifold: &Service,
	from: u64,
	to: u64,
	budget: usize,
) -> Result<(Cost, Vec<Delta>)> {
	let from = version_of(manifold, from).await?;
	let to = version_of(manifold, to).await?;
	let (cost, deltas) = manifold.delta_costed(&from, &to, budget).await?;

	Ok((cost, deltas.collect()))
}

/// Asserts when an unbounded read falls back.
///
/// It falls back exactly when a dense chain version lies above the lower anchor
/// and at or below the higher.
async fn indexed_unless_dense(manifold: &Service, oracle: &Oracle, from: u64, to: u64) -> Result {
	let (cost, _) = costed(manifold, from, to, UNBOUNDED).await?;
	let Anchors { hi, lo, .. } = Anchors::new(oracle_at(oracle, from), oracle_at(oracle, to));
	let dense = oracle.handles().any(|handle| {
		handle > lo
			&& handle <= hi
			&& oracle.kind(handle) == Kind::Chain
			&& oracle.index(handle) == Index::Dense
	});

	let room_id = oracle.room_id();

	assert_eq!(cost.fallback, dense, "{room_id}'s delta from {from} to {to} falls back");

	Ok(())
}

fn oracle_at(oracle: &Oracle, handle: u64) -> At {
	match oracle.kind(handle) {
		| Kind::Chain => At::Chain(handle),
		| Kind::Side { group, anchor } => At::Side { group, position: handle, anchor },
	}
}

/// Lists the pairs of handles a random history is read at.
///
/// They are every pair among every seventh handle, and each handle with its
/// predecessor both ways.
fn sweep(oracle: &Oracle) -> impl Iterator<Item = (u64, u64)> + '_ {
	let sevenths: Vec<_> = oracle.handles().step_by(7).collect();
	let neighbours = oracle
		.handles()
		.tuple_windows()
		.flat_map(|(a, b)| [(a, b), (b, a)]);

	sevenths
		.clone()
		.into_iter()
		.cartesian_product(sevenths)
		.chain(neighbours)
}

fn stored(manifold: &Service) -> Result<(Oracle, [Oracle; 2])> {
	let fixed = deltas(room_id!("!z:x"));
	let histories = [
		Oracle::random(room_id!("!x:x"), 1001, 5, 160),
		Oracle::random(room_id!("!y:x"), 1002, 6, 160),
	];

	store(manifold, &fixed)?;
	histories
		.iter()
		.try_for_each(|oracle| store(manifold, oracle))?;

	Ok((fixed, histories))
}

fn expected_deltas() -> [HandleCase; 9] {
	[
		(3002, 3004, vec![set(MEMBER, "a", 1)], "two side versions on one anchor"),
		(
			3014,
			3016,
			vec![set(MEMBER, "b", 2), set(MEMBER, "d", 6)],
			"a continued group against the group that copied it",
		),
		(
			3000,
			3006,
			vec![set(MEMBER, "a", 4), unset(MEMBER, "")],
			"a removal in the span",
		),
		(
			3006,
			3012,
			vec![set(MEMBER, "a", 1), set(MEMBER, "b", 5), set(MEMBER, "", 9)],
			"across a dense version",
		),
		(
			3012,
			3006,
			vec![set(MEMBER, "a", 4), set(MEMBER, "b", 2), unset(MEMBER, "")],
			"backward",
		),
		(3008, 3010, vec![], "over a version that changed nothing"),
		(3000, 3008, vec![], "unequal versions with equal content"),
		(
			3004,
			3012,
			vec![set(MEMBER, "b", 5), unset(MEMBER, "c")],
			"a side version against a chain version",
		),
		(3018, 3012, vec![unset(MEMBER, "e")], "a cell new in the span, read backward"),
	]
}

/// Builds chain, dense and side versions of one room.
///
/// 3002 and 3004 start groups over 3000; 3014 continues 3002's group, and 3016
/// copies it into a group of its own. 3008 restores 3000's content, 3010
/// changes nothing, and 3018 sets a cell no earlier version holds.
fn deltas(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(3000, &[
		set(MEMBER, "a", 1),
		set(MEMBER, "b", 2),
		set(MEMBER, "aa", 8),
		set(MEMBER, "", 9),
	]);

	oracle.side(3002, 3000, &[unset(MEMBER, "a"), set(MEMBER, "c", 3)]);
	oracle.side(3004, 3000, &[set(MEMBER, "c", 3)]);
	oracle.chain(3006, &[set(MEMBER, "a", 4), unset(MEMBER, "")]);
	oracle.chain(3008, &[set(MEMBER, "a", 1), set(MEMBER, "", 9)]);
	oracle.chain(3010, &[]);
	oracle.dense(3012, &[set(MEMBER, "b", 5)]);
	oracle.side(3014, 3002, &[set(MEMBER, "b", 7)]);
	oracle.side(3016, 3002, &[set(MEMBER, "d", 6)]);
	oracle.chain(3018, &[set(MEMBER, "e", 10)]);
	oracle
}

/// Builds the versions the walk's budget and fallbacks are read at.
///
/// 4002 to 4020 each set one cell, 4022 to 4040 change nothing, 4042 is dense,
/// 4044 and 4046 start groups over 4000, and 4048 sets three cells.
fn walks(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(4000, &[set(MEMBER, "a", 1), set(MEMBER, "b", 2)]);

	for (position, event) in (4002..=4020).step_by(2).zip(10..) {
		oracle.chain(position, &[set(MEMBER, "a", event)]);
	}

	for position in (4022..=4040).step_by(2) {
		oracle.chain(position, &[]);
	}

	oracle.dense(4042, &[set(MEMBER, "b", 3)]);
	oracle.side(4044, 4000, &[set(MEMBER, "c", 4), set(MEMBER, "d", 5), unset(MEMBER, "a")]);
	oracle.side(4046, 4000, &[set(MEMBER, "c", 4)]);
	oracle.chain(4048, &[set(MEMBER, "e", 6), set(MEMBER, "f", 7), set(MEMBER, "g", 8)]);
	oracle
}

fn damage_group(manifold: &Service, room_id: &RoomId) -> Result {
	let damaged: SideKey<'_> = (room_id, 3004, MEMBER, "c", Position(3004));

	manifold
		.db
		.roomgroupcellposition_shorteventid
		.insert(&serialize_key(damaged)?, [0_u8; 3]);

	Ok(())
}

/// Damages chain 3006's row for `(t,a)`, returning versions 3000 and 3006.
async fn damaged_chain(manifold: &Service, room_id: &RoomId) -> Result<(Version, Version)> {
	let damaged: MainKey<'_> = (room_id, MEMBER, "a", Position(3006));

	manifold
		.db
		.roomcellposition_shorteventid
		.insert(&serialize_key(damaged)?, [0_u8; 3]);

	let first = version_of(manifold, 3000).await?;
	let changed = version_of(manifold, 3006).await?;

	Ok((first, changed))
}

fn pair(state_key: &str, hi: ShortEventId, lo: ShortEventId) -> Pair {
	(cell(MEMBER, state_key), Some(hi), Some(lo))
}

fn row(state_key: &str, position: u64, event: Option<ShortEventId>) -> Row {
	(cell(MEMBER, state_key), position, event)
}

fn chain_version(room_id: &RoomId, position: u64) -> Version {
	Version {
		room_id: room_id.to_owned(),
		at: At::Chain(position),
	}
}
