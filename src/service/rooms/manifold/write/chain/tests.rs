use std::{
	collections::{BTreeMap, HashMap},
	iter::repeat_with,
};

use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Chained, Changes, Parent, Prepared, appended, fold_cell, wanted};
use crate::{
	rooms::{
		manifold::{
			Service,
			meta::Kind,
			tests::{
				oracle::{Oracle, Seeded, TYPES, cell, set, unset},
				rows::store,
				writer::{is_inconsistent, point},
			},
		},
		short::ShortStateHash,
	},
	test_utils::fixture,
};

type State = HashMap<TypeStateKey, ShortEventId>;

const MEMBER: &str = TYPES[0];
const CREATE: &str = "m.room.create";
const JOINER: &str = "@j:x";

// This type extends `T`, so its cells sort before `T`'s.
const TA: &str = "ta";
const T: &str = "t";

/// A prepare reads the event's cell at the room's tail, keeps the room's state
/// when the event is already there, and refuses a tail that names no chain
/// version of the room.
///
/// Prepares write nothing, so the cases share their rooms.
#[tokio::test]
async fn cell_prepares_read_the_replaced_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!p:x");

	store(manifold, &versions(room_id))?;
	point(services, room_id, 102).await;

	let added = chained(prepared(manifold, room_id, MEMBER, "e", 5).await?);

	assert_eq!(added.parent, Parent::Committed(102), "prepared against the tail");
	assert_eq!(added.changes(), [set(MEMBER, "e", 5)], "the event's cell changes");
	assert_eq!(added.replaced(), None, "a cell absent at the tail replaces nothing");

	let replacing = chained(prepared(manifold, room_id, MEMBER, "b", 6).await?);

	assert_eq!(replacing.replaced(), Some(2), "the tail's value of the cell is replaced");

	let restoring = chained(prepared(manifold, room_id, MEMBER, "a", 7).await?);

	assert_eq!(restoring.replaced(), None, "a cell removed at the tail, read at the tail");

	let kept = prepared(manifold, room_id, MEMBER, "c", 3).await?;

	assert_kept(&kept, 102, "an event already in place");

	point(services, room_id, 104).await;

	let side = prepared(manifold, room_id, MEMBER, "a", 1).await;

	assert!(refused(&side), "a pointer naming a side version: {side:?}");

	let pointerless = room_id!("!p:x.y");
	let first = chained(prepared(manifold, pointerless, CREATE, "", 9).await?);

	assert_eq!(first.parent, Parent::Absent, "a room without state has no parent");
	assert_eq!(first.changes(), [set(CREATE, "", 9)], "the first version holds the event");
	assert_eq!(first.replaced(), None, "the first version replaces nothing");

	for (room_id, handle, message) in [
		(room_id!("!c:x"), 999, "a pointer whose handle has no meta row"),
		(room_id!("!e:x"), 100, "a pointer naming another room's version"),
	] {
		point(services, room_id, handle).await;

		let refusal = prepared(manifold, room_id, MEMBER, "a", 1).await;

		assert!(refused(&refusal), "{message}: {refusal:?}");
	}

	let damaged = room_id!("!f:x");

	services.db["roomid_shortstatehash"].insert(damaged.as_bytes(), [1, 2, 3]);

	let unreadable = prepared(manifold, damaged, MEMBER, "a", 1).await;

	assert!(
		unreadable
			.as_ref()
			.is_err_and(|error| !is_inconsistent(error)),
		"an unreadable pointer is its read's error: {unreadable:?}",
	);

	Ok(())
}

fn assert_kept(prepared: &Prepared, tail: ShortStateHash, case: &str) {
	assert_eq!(prepared.tail, Some(tail), "{case}: {prepared:?}");
	assert!(prepared.version.is_none(), "{case} mints no version: {prepared:?}");
}

/// The merge adds, changes and removes cells in stored order, keeps the cells
/// the state leaves as they are, and counts each base cell read once.
///
/// The state comes in its own order, which is not the stored one.
#[test]
fn fold_cell_takes_the_difference_in_stored_order() {
	let base = [(cell(TA, "a"), 4), (cell(T, "a"), 1), (cell(T, "b"), 2), (cell(T, "c"), 3)];
	let state = BTreeMap::from([
		(cell("aa", "x"), 8),
		(cell(TA, "a"), 4),
		(cell(T, "a"), 1),
		(cell(T, "b"), 5),
		(cell(T, "d"), 6),
		(cell(T, ""), 7),
	]);

	let wanted = wanted(state.iter().map(|(cell, event)| (cell, *event)));
	let (changes, rest, read) = base
		.into_iter()
		.fold((Changes::new(), wanted, 0), fold_cell);

	let changes = appended(changes, rest);
	let expected =
		[set("aa", "x", 8), set(T, "b", 5), unset(T, "c"), set(T, "d", 6), set(T, "", 7)];

	assert_eq!(changes.as_slice(), expected, "the changes, in stored order");
	assert_eq!(read, 4, "each base cell read once");
}

/// A full prepare changes the cells where the state and the tail differ, keeps
/// a room whose state is the tail's, and starts a room without state.
///
/// Across a random history, each sampled version's state prepares as the
/// oracle's delta from the tail to it, and a pointer naming a side version is
/// refused.
#[tokio::test]
async fn full_prepares_diff_against_the_tail() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!f:x");
	let tail = [(T, "a", 1), (T, "b", 2), (T, "c", 3), (TA, "a", 4)];

	store(manifold, &chain_of(room_id, 200, &tail))?;
	point(services, room_id, 200).await;

	let wanted = state([(T, "a", 1), (T, "b", 5), (T, "d", 6), (TA, "a", 4)]);
	let changed = chained(full(manifold, room_id, &wanted).await?);
	let expected = [set(T, "b", 5), unset(T, "c"), set(T, "d", 6)];

	assert_eq!(changed.parent, Parent::Committed(200), "prepared against the tail");
	assert_eq!(changed.changes(), expected, "the cells that differ, in stored order");
	assert_eq!(changed.replaced(), None, "a full prepare replaces no one cell");

	let kept = full(manifold, room_id, &state(tail)).await?;

	assert_kept(&kept, 200, "the tail's own state");

	let trailing = chained(full(manifold, room_id, &state([(TA, "a", 4), (T, "a", 1)])).await?);

	assert_eq!(
		trailing.changes(),
		[unset(T, "b"), unset(T, "c")],
		"the tail's cells past the state's last are removed",
	);

	let first = chained(full(manifold, room_id!("!f:x.y"), &wanted).await?);
	let expected = [set(TA, "a", 4), set(T, "a", 1), set(T, "b", 5), set(T, "d", 6)];

	assert_eq!(first.parent, Parent::Absent, "a room without state has no parent");
	assert_eq!(first.changes(), expected, "every cell set, in stored order");

	let empty = chained(full(manifold, room_id!("!f:x.y"), &State::new()).await?);

	assert_eq!(empty.parent, Parent::Absent, "a room without state mints an empty state");
	assert!(empty.changes().is_empty(), "an empty first state sets no cell: {empty:?}");

	let missing = room_id!("!f:x.z");

	point(services, missing, 999).await;

	let refusal = full(manifold, missing, &wanted).await;

	assert!(refused(&refusal), "a pointer whose handle has no meta row: {refusal:?}");

	let random = room_id!("!g:x");
	let oracle = Oracle::random(random, 3001, 23, 60);
	let tail = oracle
		.chain_at(u64::MAX)
		.expect("a history starts on the chain");

	store(manifold, &oracle)?;
	point(services, random, tail).await;

	for handle in drawn(&oracle, 24, 20) {
		prepares_its_delta(manifold, &oracle, tail, handle).await?;
	}

	let side = oracle
		.handles()
		.find(|&handle| oracle.kind(handle) != Kind::Chain)
		.expect("a history has side versions");

	point(services, random, side).await;

	let refusal = full(manifold, random, &wanted).await;

	assert!(refused(&refusal), "a pointer naming a side version: {refusal:?}");

	Ok(())
}

/// The second transition reads the joiner's cell as the first leaves it: the
/// first's own change, or the tail's value through a first that leaves it
/// alone.
///
/// A new first stages the second after it; a kept first makes the tail the
/// second's parent. A second that changes nothing prepares none.
#[tokio::test]
async fn next_prepares_read_the_staged_first() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!n:x");

	store(manifold, &chain_of(room_id, 300, &[(MEMBER, JOINER, 10), (T, "a", 1)]))?;
	point(services, room_id, 300).await;

	let first = full(manifold, room_id, &state([(T, "a", 1)])).await?;
	let joined = expect_join(next(manifold, room_id, &first, 11).await?);

	assert_eq!(joined.parent, Parent::Staged, "a new first is staged before it");
	assert_eq!(joined.changes(), [set(MEMBER, JOINER, 11)], "the join's cell changes");
	assert_eq!(joined.replaced(), None, "the first's removal is read, not the tail's leave");

	let first = full(manifold, room_id, &state([(MEMBER, JOINER, 10), (T, "a", 2)])).await?;
	let joined = expect_join(next(manifold, room_id, &first, 11).await?);

	assert_eq!(joined.replaced(), Some(10), "the tail's leave, through the first");

	let first = full(manifold, room_id, &state([(MEMBER, JOINER, 11), (T, "a", 1)])).await?;
	let joined = next(manifold, room_id, &first, 11).await?;

	assert!(joined.is_none(), "a first holding the join: {joined:?}");

	let first = full(manifold, room_id, &state([(MEMBER, JOINER, 10), (T, "a", 1)])).await?;

	assert_kept(&first, 300, "the tail's own state");

	let joined = expect_join(next(manifold, room_id, &first, 11).await?);

	assert_eq!(joined.parent, Parent::Committed(300), "a kept first leaves the tail as parent");
	assert_eq!(joined.replaced(), Some(10), "the tail's leave");

	let held = room_id!("!n:x.y");

	store(manifold, &chain_of(held, 310, &[(MEMBER, JOINER, 11)]))?;
	point(services, held, 310).await;

	let first = full(manifold, held, &state([(MEMBER, JOINER, 11)])).await?;
	let joined = next(manifold, held, &first, 11).await?;

	assert_kept(&first, 310, "the tail's own state");
	assert!(joined.is_none(), "a tail holding the join: {joined:?}");

	let fresh = room_id!("!n:x.z");
	let first = full(manifold, fresh, &state([(CREATE, "", 1)])).await?;
	let joined = expect_join(next(manifold, fresh, &first, 11).await?);

	assert_eq!(joined.parent, Parent::Staged, "a room's first version is staged before it");
	assert_eq!(joined.replaced(), None, "a room without state holds no join");

	Ok(())
}

/// Builds room state whose tail, at 102, sits below a newer chain version and
/// a side version.
///
/// The cell `a` is set at 100, removed at the tail, and set again at 103.
fn versions(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(100, &[set(MEMBER, "a", 1), set(MEMBER, "b", 2)]);
	oracle.chain(102, &[unset(MEMBER, "a"), set(MEMBER, "c", 3)]);
	oracle.chain(103, &[set(MEMBER, "a", 8)]);
	oracle.side(104, 100, &[set(MEMBER, "d", 4)]);
	oracle
}

fn chain_of(room_id: &RoomId, position: u64, cells: &[(&str, &str, ShortEventId)]) -> Oracle {
	let edits = cells
		.iter()
		.map(|&(kind, state_key, event)| set(kind, state_key, event))
		.collect_vec();

	let mut oracle = Oracle::new(room_id);

	oracle.chain(position, &edits);
	oracle
}

fn state<const N: usize>(cells: [(&str, &str, ShortEventId); N]) -> State {
	cells
		.into_iter()
		.map(|(kind, state_key, event)| (cell(kind, state_key), event))
		.collect()
}

/// Draws handles of a history, the same ones for the same seed.
///
/// The draws are with replacement, so a handle can come up more than once.
fn drawn(oracle: &Oracle, seed: u64, count: usize) -> Vec<u64> {
	let handles = oracle.handles().collect_vec();
	let mut seeded = Seeded::new(seed);

	repeat_with(|| handles[seeded.below(handles.len())])
		.take(count)
		.collect()
}

async fn prepares_its_delta(
	manifold: &Service,
	oracle: &Oracle,
	tail: u64,
	handle: u64,
) -> Result {
	let wanted = oracle.full(handle).into_iter().collect();
	let delta = oracle.delta(tail, handle);

	let prepared = full(manifold, oracle.room_id(), &wanted).await?;

	assert_eq!(prepared.tail, Some(tail), "{handle}'s state prepared at the tail");

	match prepared.version {
		| None => assert!(delta.is_empty(), "{handle}'s state kept, its delta {delta:?}"),
		| Some(version) => {
			assert!(!delta.is_empty(), "{handle}'s state equals the tail's yet mints");
			assert_eq!(version.parent, Parent::Committed(tail), "{handle} over the tail");
			assert_eq!(version.changes(), delta, "{handle}'s state as its delta");
		},
	}

	Ok(())
}

async fn full(manifold: &Service, room_id: &RoomId, state: &State) -> Result<Prepared> {
	let cells = state.iter().map(|(cell, event)| (cell, *event));

	manifold.prepare_full(room_id, cells).await
}

async fn next(
	manifold: &Service,
	room_id: &RoomId,
	first: &Prepared,
	event: ShortEventId,
) -> Result<Option<Chained>> {
	let kind = StateEventType::from(MEMBER);

	manifold
		.prepare_next(room_id, first, &kind, JOINER, event)
		.await
}

async fn prepared(
	manifold: &Service,
	room_id: &RoomId,
	kind: &str,
	state_key: &str,
	event: ShortEventId,
) -> Result<Prepared> {
	let kind = StateEventType::from(kind);

	manifold
		.prepare_cell(room_id, &kind, state_key, event)
		.await
}

fn chained(prepared: Prepared) -> Chained {
	prepared
		.version
		.expect("a new chain version is prepared")
}

fn expect_join(next: Option<Chained>) -> Chained { next.expect("the join prepares a version") }

fn refused(prepared: &Result<Prepared>) -> bool { prepared.as_ref().is_err_and(is_inconsistent) }
