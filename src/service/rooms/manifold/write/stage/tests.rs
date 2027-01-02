use std::{
	collections::BTreeMap,
	iter::{once, repeat_with},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering::Relaxed},
	},
};

use futures::TryStreamExt;
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{
	Error, Result,
	config::Figment,
	itertools::Itertools,
	utils::{IterStream, result::NotFound},
};
use tuwunel_database::{Interfix, KeyBuf, Txn};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::Staged;
use crate::{
	Services,
	rooms::{
		manifold::{
			At, Chained, Prepared, Service, current_rows,
			key::{IndexKey, Position, RoomPrefix, SideKey, encoded_cmp, key_buf},
			meta::{TailKey, decode_tail},
			tests::{
				oracle::{Edit, Oracle, STATE_KEYS, Seeded, TYPES, cell, set},
				rows::store,
				writer::{
					assert_versions, chain_of, commit_cell, current_rows_of, executed,
					expected_current, expected_rows, is_inconsistent, point, position, resolved,
					side_of,
				},
			},
		},
		state::RoomMutexGuard,
	},
	test_utils::{ExpectedRow, WatchedRow, expected_at_write, fixture, one_write},
};

const POINTERS: &str = "roomid_shortstatehash";
const MAIN: &str = "roomcellposition_shorteventid";
const SIDE: &str = "roomgroupcellposition_shorteventid";
const INDEX: &str = "roomposition_changedcells";
const META: &str = "shortstatehash_statemeta";

const MEMBER: &str = TYPES[0];
const CREATE: &str = "m.room.create";
const JOINER: &str = "@j:x";
const T: &str = "t";

const STEPS: u64 = 24;

const FIRST_EVENT_ID: ShortEventId = 100;

/// Each write publishes a version's rows, the room's current state and its
/// pointer together, and each stored version reads as the oracle that mirrors the
/// stages.
///
/// The current state left at the end is the last version's, its removed cells
/// gone. Its map orders a cell before its extensions, which the oracle does not.
///
/// Single cells and full states alternate over a room started without state;
/// every eighth step re-sends an event the tail already holds, which stages
/// nothing.
#[tokio::test]
async fn staged_versions_land_in_one_write_and_read_as_the_oracle() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = walked();
	let first = prepared(&services.manifold, room_id, T, "a", 1).await?;
	let oracle = probed(services, Oracle::new(room_id), first, &[set(T, "a", 1)]).await?;
	let steps = (0..STEPS).zip(drawn_cells(41, STEPS));

	let oracle = steps
		.try_stream()
		.try_fold(oracle, |oracle, step| advance(services, oracle, step))
		.await?;

	let tail = oracle
		.chain_at(u64::MAX)
		.expect("the walk leaves state");

	let (version, cells) = current_rows_of(services, room_id).await?;
	let cells = cells
		.into_iter()
		.sorted_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.collect_vec();

	assert_eq!(cells, oracle.full(tail), "the current state is the last version's");
	assert_eq!(version, Some(tail), "the current state names the last version");
	assert_eq!(pointer(services, room_id).await?, Some(tail), "the pointer names it too");
	assert_versions(&services.manifold, &oracle).await?;

	Ok(())
}

/// A join's two versions stage in one write, in order, and the pointer names
/// the second.
///
/// The room's state after the write must be the state after both transitions,
/// with the first still readable at its own handle.
#[tokio::test]
async fn a_two_version_stage_points_at_the_last() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!t:x");
	let tail = position(services);
	let oracle = chain_of(Oracle::new(room_id), tail, &[set(MEMBER, JOINER, 10), set(T, "a", 1)]);

	store(manifold, &oracle)?;
	point(services, room_id, tail).await;

	let wanted =
		BTreeMap::from([(cell(MEMBER, JOINER), 10), (cell(T, "a"), 1), (cell(T, "b"), 5)]);

	let [first, second] = joined_over(manifold, room_id, &wanted).await?;

	assert_eq!(first.changes(), [set(T, "b", 5)], "the first sets the response's new cell");
	assert_eq!(second.changes(), [set(MEMBER, JOINER, 11)], "the second sets the join");

	let (txn, staged, state_lock) = stage(services, room_id, [first, second]).await?;

	txn.execute();
	drop(state_lock);

	let [p1, p2] = staged.handles[..] else {
		panic!("two handles staged: {:?}", staged.handles);
	};

	assert!(p1 > tail && p2 > p1, "the positions rise in order: {tail}, {p1}, {p2}");
	assert_eq!(pointer(services, room_id).await?, Some(p2), "the pointer names the second");

	let oracle = chain_of(oracle, p1, &[set(T, "b", 5)]);
	let oracle = chain_of(oracle, p2, &[set(MEMBER, JOINER, 11)]);

	assert_versions(manifold, &oracle).await
}

/// A write of two versions leaves the room's current state at the second.
///
/// In the first room the response's state adds a cell and the join sets another. In
/// the second the response lacks the member the join sets, so one write deletes the
/// member's row and then writes it, and the row stands.
#[tokio::test]
async fn a_two_version_write_leaves_the_last_versions_current_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let member = (cell(MEMBER, JOINER), 10);
	let (a, b) = ((cell(T, "a"), 1), (cell(T, "b"), 5));
	let joined = (cell(MEMBER, JOINER), 11);

	let response = BTreeMap::from([member, a.clone(), b.clone()]);

	assert_joined_state(services, room_id!("!t:x"), response, &[joined.clone(), a.clone(), b])
		.await?;

	let response = BTreeMap::from([a.clone()]);

	assert_joined_state(services, room_id!("!t:x.y"), response, &[joined, a]).await
}

/// Joins a room that holds a member and a cell over a response's state, and
/// checks the current state the write leaves.
///
/// The write is indexed, as a remote join's is. The current state is compared with
/// the cells given and with what the join's version reads as, so neither can be
/// wrong alone.
async fn assert_joined_state(
	services: &Services,
	room_id: &RoomId,
	response: BTreeMap<TypeStateKey, ShortEventId>,
	left: &[(TypeStateKey, ShortEventId)],
) -> Result {
	let manifold = &services.manifold;

	commit_cell(services, room_id, MEMBER, JOINER, 10).await?;
	commit_cell(services, room_id, T, "a", 1).await?;

	let versions = joined_over(manifold, room_id, &response).await?;
	let txn = services.db.indexed_txn();
	let (txn, staged, state_lock) = stage_in(services, txn, room_id, versions).await?;

	txn.execute();
	drop(state_lock);

	let newest = staged.newest();
	let (version, cells) = current_rows_of(services, room_id).await?;
	let full: Vec<_> = manifold
		.version_full(&resolved(manifold, newest).await?)
		.try_collect()
		.await?;

	assert_eq!(cells, left, "{room_id}'s current state is the join's");
	assert_eq!(version, Some(newest), "{room_id}'s current state names the join's version");
	assert_eq!(full, left, "{room_id}'s version reads as its current state");

	Ok(())
}

/// The oldest version's count stays unretired until the write that stages it
/// is visible, for one version and for two.
///
/// A reader that follows the retired frontier must not pass the first version
/// before its rows can be read.
#[tokio::test]
async fn the_first_count_is_held_until_the_write_commits() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;

	let single = room_id!("!h:x");
	let first = created(manifold, single, 1).await?;

	held_until_written(services, single, vec![first]).await?;

	let pair = room_id!("!h:x.y");
	let first = prepared(manifold, pair, CREATE, "", 2).await?;
	let second = joined(manifold, pair, &first).await?;

	held_until_written(services, pair, vec![chained(first), second]).await
}

/// A version prepared against another pointer than the room's is refused
/// before any count is drawn.
///
/// The pointer may have moved, been removed, or been set where there was none.
/// A later version must also be prepared after the one staged before it, or the
/// whole stage is refused.
#[tokio::test]
async fn a_moved_pointer_refuses_the_stage_before_any_count() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!m:x");
	let c1 = position(services);
	let c2 = position(services);
	let oracle = chain_of(Oracle::new(room_id), c1, &[set(T, "a", 1)]);
	let oracle = chain_of(oracle, c2, &[set(T, "a", 2)]);

	store(manifold, &oracle)?;
	point(services, room_id, c1).await;

	let stale = chained(prepared(manifold, room_id, T, "b", 3).await?);

	point(services, room_id, c2).await;
	refused_before_a_count(services, room_id, vec![stale], "a moved pointer").await?;

	assert_eq!(pointer(services, room_id).await?, Some(c2), "the pointer stays where it moved");

	let over_c2 = chained(prepared(manifold, room_id, T, "b", 3).await?);

	services.db[POINTERS].remove(room_id.as_bytes());
	refused_before_a_count(services, room_id, vec![over_c2], "a removed pointer").await?;

	let fresh = room_id!("!m:x.y");
	let absent = created(manifold, fresh, 4).await?;

	point(services, fresh, c2).await;
	refused_before_a_count(services, fresh, vec![absent], "a pointer set since").await?;

	point(services, room_id, c2).await;

	let a = chained(prepared(manifold, room_id, T, "b", 5).await?);
	let b = chained(prepared(manifold, room_id, T, "c", 6).await?);
	let refusal = attempt(services, room_id, [a, b]).await;

	assert!(refused(&refusal), "a second version over the tail: {refusal:?}");
	assert_eq!(pointer(services, room_id).await?, Some(c2), "the pointer stays at the tail");

	Ok(())
}

/// A drawn position that does not rise above its predecessor's is refused.
///
/// The first version's predecessor is the room's tail; a later version's is the
/// version staged before it, so a second position above the tail but below the
/// first's is refused too.
#[tokio::test]
async fn a_position_not_above_its_parent_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!r:x");
	let tail = position(services);

	store(manifold, &chain_of(Oracle::new(room_id), tail, &[set(T, "a", 1)]))?;
	point(services, room_id, tail).await;

	let version = chained(prepared(manifold, room_id, T, "b", 2).await?);
	let drawn = services.globals.pending_count().end;

	manifold.next_position.store(tail, Relaxed);

	let refusal = attempt(services, room_id, [version]).await;

	assert!(refused(&refusal), "a position at the tail: {refusal:?}");
	assert_eq!(
		services.globals.pending_count().end,
		drawn.saturating_add(1),
		"the refused version drew one count",
	);

	assert_eq!(pointer(services, room_id).await?, Some(tail), "the pointer stays at the tail");
	assert_eq!(
		manifold.resolve(drawn.saturating_add(1)).await?,
		None,
		"no version at the drawn count",
	);

	let first = prepared(manifold, room_id, T, "b", 3).await?;
	let second = joined(manifold, room_id, &first).await?;

	manifold
		.next_position
		.store(u64::MAX.saturating_sub(1), Relaxed);

	let refusal = attempt(services, room_id, [chained(first), second]).await;

	assert!(refused(&refusal), "a second position below the first's: {refusal:?}");
	assert_eq!(pointer(services, room_id).await?, Some(tail), "the pointer stays at the tail");

	Ok(())
}

/// A room without state that still holds rows loses them in the write of its
/// first version.
///
/// The meta rows of the versions they name and their groups' tail rows go with
/// them, and so does an old current state, whatever version it names. A neighbour
/// whose id extends the room's keeps its own rows.
#[tokio::test]
async fn a_room_without_state_clears_what_it_kept_in_its_first_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!c:x");
	let left = left_behind(room_id);

	store(manifold, &left)?;

	let neighbour = room_id!("!c:x.y");
	let kept = chain_of(Oracle::new(neighbour), 701, &[set(T, "a", 9)]);

	store(manifold, &kept)?;
	point(services, neighbour, 701).await;

	let old_cells = [set(T, "a", 1), set(T, "aa", 2)];

	keep_current(services, room_id, 999, &old_cells);
	keep_current(services, neighbour, 701, &[set(T, "a", 9)]);

	let first = created(manifold, room_id, 10).await?;
	let changes = first.changes().to_vec();
	let (txn, staged, state_lock) = stage(services, room_id, [first]).await?;
	let created = staged.handles[0];
	let new_rows = expected_rows(room_id, At::Chain(created), &changes);
	let old_current = old_cells.map(|(cell, _)| (cell, None));
	let deleted = expected_current(room_id, created, &old_current)
		.into_iter()
		.skip(1);

	let current = expected_current(room_id, created, &changes)
		.into_iter()
		.chain(deleted);

	let old_rows = left
		.handles()
		.flat_map(|handle| expected_rows(room_id, left.at(handle), left.rows(handle)))
		.map(|(map, key, _)| (map, key, None));

	let rows = new_rows
		.iter()
		.cloned()
		.chain(once(pointer_row(room_id, created)))
		.chain(current)
		.chain(old_rows)
		.collect_vec();

	let seen = expected_at_write(services, &rows, executed(txn)).await?;

	drop(state_lock);

	assert_eq!(seen, vec![Some(true); rows.len()], "the clearing lands with the version");
	assert_eq!(
		current_rows_of(services, room_id).await?,
		(Some(created), vec![(cell(CREATE, ""), 10)]),
		"the current state is the first version's alone",
	);

	assert_eq!(
		current_rows_of(services, neighbour).await?,
		(Some(701), vec![(cell(T, "a"), 9)]),
		"the neighbour keeps its current state",
	);

	for handle in left.handles() {
		let resolved = manifold.resolve(handle).await?;

		assert_eq!(resolved, None, "{handle} no longer resolves: {resolved:?}");
	}

	let only = |map: &str| {
		new_rows
			.iter()
			.filter(|row| row.0 == map)
			.map(|row| row.1.clone())
			.collect_vec()
	};

	assert_eq!(
		keys(services, MAIN, room_id).await?,
		only(MAIN),
		"the main map holds the create",
	);

	assert_eq!(keys(services, SIDE, room_id).await?, only(SIDE), "the side map holds nothing");
	assert_eq!(
		keys(services, INDEX, room_id).await?,
		only(INDEX),
		"the index holds the new row",
	);

	let tail = key_buf::<TailKey>((704, Interfix));
	let tail = services.db[META].get(&tail).await;

	assert!(tail.is_err_and(|error| error.is_not_found()), "the group's tail row is gone");

	assert_versions(manifold, &kept).await
}

/// Writes a room's current state alone, whatever its chain holds.
///
/// The version it names need not exist, as in rows no pointer vouches for.
fn keep_current(services: &Services, room_id: &RoomId, version: u64, cells: &[Edit]) {
	let cells = cells.iter().map(|(cell, event)| (cell, *event));

	services
		.manifold
		.stage_currents(services.db.txn(), current_rows(room_id, version, cells))
		.execute();
}

/// An undecodable key under the room's prefix refuses the room's first write.
///
/// The scan that meets it runs before any count is drawn.
#[tokio::test]
async fn an_undecodable_key_refuses_the_first_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!u:x");
	let parts: [&[u8]; 3] = [room_id.as_bytes(), b"\xFFt\xFFa\xFF", &[1, 2, 3]];

	services.db[MAIN].insert(&parts.concat(), b"");

	let first = created(manifold, room_id, 1).await?;

	refused_with(services, room_id, vec![first], "an undecodable key", is_codec).await?;

	assert_eq!(pointer(services, room_id).await?, None, "no pointer written");

	Ok(())
}

/// Keys that name another room's versions are cleared without those versions.
///
/// `!k:x` holds an index key at a chain version of `!o:x`, a side key in one of
/// its groups, and an index key at a version whose meta row does not decode. Its
/// first write deletes the three keys. `!o:x` keeps its versions and its group's
/// tail, and the undecodable row, which names no room, stays. A failed read of the
/// meta rows refuses the write instead.
#[tokio::test]
async fn keys_naming_another_rooms_versions_spare_them() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!k:x");
	let other = left_behind(room_id!("!o:x"));

	store(manifold, &other)?;

	for (map, key) in [
		(INDEX, key_buf::<IndexKey<'_>>((room_id, Position(700)))),
		(INDEX, key_buf::<IndexKey<'_>>((room_id, Position(710)))),
		(SIDE, key_buf::<SideKey<'_>>((room_id, 704, T, "a", Position(706)))),
	] {
		services.db[map].insert(&key, b"");
	}

	services.db[META].insert(&key_buf(710_u64), b"\xEE");

	let first = created(manifold, room_id, 10).await?;

	manifold.meta_read.fail();
	refused_with(services, room_id, [first], "an unread meta row", is_database).await?;
	manifold.meta_read.recover();

	let first = created(manifold, room_id, 10).await?;
	let (txn, staged, state_lock) = stage(services, room_id, [first]).await?;

	txn.execute();
	drop(state_lock);
	assert_versions(manifold, &other).await?;

	let tail = services.db[META]
		.get(&key_buf::<TailKey>((704, Interfix)))
		.await
		.and_then(|tail| decode_tail(&tail));

	assert_eq!(tail.ok(), Some(706), "the other room's group lost its tail");

	let undecodable = services.db[META].get(&key_buf(710_u64)).await;

	assert!(undecodable.is_ok(), "a meta row naming no room is deleted");

	let first = key_buf::<IndexKey<'_>>((room_id, Position(staged.handles[0])));
	let index = keys(services, INDEX, room_id).await?;
	let side = keys(services, SIDE, room_id).await?;

	assert_eq!(index, [first], "the index map keeps a stray key");
	assert!(side.is_empty(), "the side map keeps a stray key: {side:?}");

	Ok(())
}

/// Builds the room state a purge left part way.
///
/// It holds two chain versions, the second changing nothing, and a group of two
/// side versions over the first.
fn left_behind(room_id: &RoomId) -> Oracle {
	let oracle = chain_of(Oracle::new(room_id), 700, &[set(T, "a", 1)]);
	let oracle = chain_of(oracle, 702, &[]);
	let oracle = side_of(oracle, 704, 700, &[set(T, "b", 2)]);

	side_of(oracle, 706, 704, &[set(T, "b", 3)])
}

/// Takes one step of the random walk and mirrors its version, if any.
///
/// Every eighth step re-sends an event the tail holds. Of the rest, even steps
/// set the drawn cell, and odd ones prepare the tail's full state with a
/// present cell removed and the drawn cell set.
async fn advance(
	services: &Arc<Services>,
	oracle: Oracle,
	(step, (drawn, removed)): (u64, (TypeStateKey, TypeStateKey)),
) -> Result<Oracle> {
	let manifold = &services.manifold;
	let room_id = walked();
	let tail = oracle
		.chain_at(u64::MAX)
		.expect("the room has state");

	let state = oracle.full(tail);
	let (present, held) = present(&state, &removed);
	let event = FIRST_EVENT_ID.saturating_add(step);

	if step % 8 == 7 {
		let pending = services.globals.pending_count();
		let kept = prepared(manifold, room_id, &present.0.to_cow_str(), &present.1, held).await?;

		assert_eq!(kept.tail, Some(tail), "step {step}: {kept:?}");
		assert!(kept.version.is_none(), "step {step} mints no version: {kept:?}");

		assert_eq!(services.globals.pending_count(), pending, "step {step} draws no count");

		return Ok(oracle);
	}

	let (version, edits) = if step.is_multiple_of(2) {
		let version = prepared(manifold, room_id, &drawn.0.to_cow_str(), &drawn.1, event).await?;

		(version, vec![(drawn, Some(event))])
	} else {
		let wanted: BTreeMap<_, _> = state
			.iter()
			.filter(|(cell, _)| cell != present)
			.cloned()
			.chain(once((drawn.clone(), event)))
			.collect();

		let cells = wanted.iter().map(|(cell, event)| (cell, *event));
		let version = manifold.prepare_full(room_id, cells).await?;

		(version, vec![(present.clone(), None), (drawn, Some(event))])
	};

	probed(services, oracle, version, &edits).await
}

/// Stages a prepared version and commits it under probes, returning the oracle
/// with the step's own edits mirrored.
///
/// Every row the version writes is probed, its rows in the room's current state
/// among them, and the room's pointer. The oracle
/// takes the edits the step meant, not the prepare's changes, so a prepare
/// that changes anything else reads differently.
async fn probed(
	services: &Arc<Services>,
	oracle: Oracle,
	version: Prepared,
	edits: &[Edit],
) -> Result<Oracle> {
	let room_id = oracle.room_id().to_owned();
	let tail = oracle.chain_at(u64::MAX);
	let version = chained(version);
	let changes = version.changes().to_vec();
	let (txn, staged, state_lock) = stage(services, &room_id, [version]).await?;
	let position = staged.handles[0];

	assert!(
		tail.is_none_or(|tail| position > tail),
		"the pointer rises: {tail:?}, {position}"
	);

	let rows = expected_rows(&room_id, At::Chain(position), &changes)
		.into_iter()
		.chain(expected_current(&room_id, position, &changes))
		.chain(once(pointer_row(&room_id, position)))
		.collect_vec();

	let seen = expected_at_write(services, &rows, executed(txn)).await?;

	drop(state_lock);

	assert_eq!(seen, vec![Some(true); rows.len()], "{position} lands in one write");

	Ok(chain_of(oracle, position, edits))
}

/// Stages versions over one write and commits it while a probe on the first
/// version's meta row checks that its count is not yet retired.
///
/// The count retires once the caller lets it go, and the frontier seen during
/// the write stays below the first version.
async fn held_until_written(
	services: &Arc<Services>,
	room_id: &RoomId,
	versions: Vec<Chained>,
) -> Result {
	let (txn, staged, state_lock) = stage(services, room_id, versions).await?;
	let first = staged.handles[0];
	let last = staged.handles.last().copied();
	let frontier = Arc::new(AtomicU64::new(u64::MAX));
	let seen_frontier = frontier.clone();
	let rows: [WatchedRow; 1] = [(META, key_buf(first))];

	let seen = one_write(services, &rows, executed(txn), move |services| {
		let globals = &services.globals;

		seen_frontier.store(globals.current_count(), Relaxed);
		!globals.count_retired(first)
	})
	.await?;

	drop(state_lock);

	assert_eq!(seen, [Some(true)], "{first}'s count retired before its write");

	drop(staged);

	let frontier = frontier.load(Relaxed);

	assert!(services.globals.count_retired(first), "{first}'s count retires once let go");
	assert!(frontier < first, "the frontier {frontier} stayed below {first}");
	assert_eq!(pointer(services, room_id).await?, last, "the pointer names the last version");

	Ok(())
}

async fn refused_before_a_count(
	services: &Services,
	room_id: &RoomId,
	versions: Vec<Chained>,
	case: &str,
) -> Result {
	refused_with(services, room_id, versions, case, is_inconsistent).await
}

async fn refused_with<Versions, Expected>(
	services: &Services,
	room_id: &RoomId,
	versions: Versions,
	case: &str,
	expected: Expected,
) -> Result
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
	Expected: Fn(&Error) -> bool,
{
	let pending = services.globals.pending_count().end;
	let refusal = attempt(services, room_id, versions).await;

	assert!(refusal.as_ref().is_err_and(&expected), "{case} refuses the stage: {refusal:?}");

	assert_eq!(services.globals.pending_count().end, pending, "{case} draws no count");

	Ok(())
}

/// Stages versions into a new write under the room's state lock.
///
/// The write comes back uncommitted, with the lock still held for its commit.
async fn stage<Versions>(
	services: &Services,
	room_id: &RoomId,
	versions: Versions,
) -> Result<(Txn, Staged, RoomMutexGuard)>
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
{
	stage_in(services, services.db.txn(), room_id, versions).await
}

/// Stages versions as `stage` does, into a write the caller opened.
async fn stage_in<Versions>(
	services: &Services,
	txn: Txn,
	room_id: &RoomId,
	versions: Versions,
) -> Result<(Txn, Staged, RoomMutexGuard)>
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
{
	let state_lock = services.state.mutex.lock(room_id).await;
	let (txn, staged) = services
		.manifold
		.stage_chain(txn, room_id, versions, &state_lock)
		.await?;

	Ok((txn, staged, state_lock))
}

/// Stages versions as `stage` does, dropping the write and the lock at once.
///
/// A later stage in the same test then never waits on a lock that a mistaken
/// success still holds.
async fn attempt<Versions>(services: &Services, room_id: &RoomId, versions: Versions) -> Result
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
{
	stage(services, room_id, versions).await.map(drop)
}

/// Draws a cell to set and a cell to remove for each step.
///
/// Both are cells of `TYPES` x `STATE_KEYS`, the same ones for the same seed.
fn drawn_cells(seed: u64, steps: u64) -> Vec<(TypeStateKey, TypeStateKey)> {
	let cells = TYPES
		.into_iter()
		.cartesian_product(STATE_KEYS)
		.collect_vec();

	let mut seeded = Seeded::new(seed);
	let mut draw = || {
		let (kind, state_key) = cells[seeded.below(cells.len())];

		cell(kind, state_key)
	};

	repeat_with(|| (draw(), draw()))
		.take(usize::try_from(steps).expect("the step count fits in usize"))
		.collect()
}

/// Finds a present cell at or after `drawn` in stored order.
///
/// Past the last cell it wraps to the first, so every draw names a present
/// cell.
fn present<'a>(
	state: &'a [(TypeStateKey, ShortEventId)],
	drawn: &TypeStateKey,
) -> (&'a TypeStateKey, ShortEventId) {
	state
		.iter()
		.find(|(cell, _)| encoded_cmp(cell, drawn).is_ge())
		.or_else(|| state.first())
		.map(|(cell, event)| (cell, *event))
		.expect("the room has state")
}

/// Prepares a room's create event as its first version.
async fn created(manifold: &Service, room_id: &RoomId, event: ShortEventId) -> Result<Chained> {
	prepared(manifold, room_id, CREATE, "", event)
		.await
		.map(chained)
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

/// Prepares a remote join's two versions: the response's state, then the join on
/// it.
///
/// Both are prepared before either is staged, as a join prepares them.
async fn joined_over(
	manifold: &Service,
	room_id: &RoomId,
	state: &BTreeMap<TypeStateKey, ShortEventId>,
) -> Result<[Chained; 2]> {
	let cells = state.iter().map(|(cell, event)| (cell, *event));
	let first = manifold.prepare_full(room_id, cells).await?;
	let second = joined(manifold, room_id, &first).await?;

	Ok([chained(first), second])
}

async fn joined(manifold: &Service, room_id: &RoomId, first: &Prepared) -> Result<Chained> {
	let kind = StateEventType::from(MEMBER);
	let next = manifold
		.prepare_next(room_id, first, &kind, JOINER, 11)
		.await?;

	Ok(next.expect("the join prepares a version"))
}

async fn keys(services: &Services, map: &str, room_id: &RoomId) -> Result<Vec<KeyBuf>> {
	let prefix = key_buf::<RoomPrefix<'_>>((room_id, Interfix));

	services.db[map]
		.raw_keys_prefix(&prefix)
		.map_ok(KeyBuf::from_slice)
		.try_collect()
		.await
}

async fn pointer(services: &Services, room_id: &RoomId) -> Result<Option<u64>> {
	services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.present()
}

fn pointer_row(room_id: &RoomId, handle: u64) -> ExpectedRow {
	let key = KeyBuf::from_slice(room_id.as_bytes());

	(POINTERS, key, Some(handle.to_be_bytes().to_vec()))
}

fn chained(prepared: Prepared) -> Chained {
	prepared
		.version
		.expect("a new chain version is prepared")
}

fn walked() -> &'static RoomId { room_id!("!s:x") }

fn refused(attempt: &Result) -> bool { attempt.as_ref().is_err_and(is_inconsistent) }

fn is_codec(error: &Error) -> bool { matches!(error, Error::SerdeDe(..)) }

fn is_database(error: &Error) -> bool { matches!(error, Error::Database(..)) }
