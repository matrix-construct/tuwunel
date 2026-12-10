use std::{
	collections::BTreeMap,
	iter::{once, repeat_with},
	sync::Arc,
};

use futures::{TryStreamExt, future::lazy};
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{
	Result,
	config::Figment,
	itertools::Itertools,
	utils::{IterStream, result::NotFound},
};
use tuwunel_database::{KeyBuf, Txn};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::Staged;
use crate::{
	Services,
	rooms::{
		manifold::{
			At, Chained, Prepared, Service,
			key::encoded_cmp,
			tests::{
				oracle::{Edit, Oracle, STATE_KEYS, Seeded, TYPES, cell, set},
				rows::store,
				writer::{assert_versions, expected_rows, point, position},
			},
		},
		state::RoomMutexGuard,
	},
	test_utils::{ExpectedRow, expected_at_write, fixture},
};

const POINTERS: &str = "roomid_shortstatehash";

const MEMBER: &str = TYPES[0];
const JOINER: &str = "@j:x";
const T: &str = "t";

const STEPS: u64 = 24;

const FIRST_EVENT_ID: ShortEventId = 100;

/// Each write publishes a version's rows and the room's pointer together, and
/// each stored version reads as the oracle that mirrors the stages.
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

	assert_versions(&services.manifold, &oracle).await?;
	assert_eq!(
		pointer(services, room_id).await?,
		oracle.chain_at(u64::MAX),
		"the pointer names the last version",
	);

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

	let cells = wanted.iter().map(|(cell, event)| (cell, *event));
	let first = manifold.prepare_full(room_id, cells).await?;
	let second = joined(manifold, room_id, &first).await?;
	let first = chained(first);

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

		assert!(
			matches!(kept, Prepared::Kept(handle) if handle == tail),
			"step {step}: {kept:?}",
		);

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
/// Every row the version writes is probed, and the room's pointer. The oracle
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
		.chain(once(pointer_row(&room_id, position)))
		.collect_vec();

	let seen = expected_at_write(services, &rows, executed(txn)).await?;

	drop(state_lock);

	assert_eq!(seen, vec![Some(true); rows.len()], "{position} lands in one write");

	Ok(chain_of(oracle, position, edits))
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
	let state_lock = services.state.mutex.lock(room_id).await;
	let (txn, staged) = services
		.manifold
		.stage_chain(services.db.txn(), versions, &state_lock)
		.await?;

	Ok((txn, staged, state_lock))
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

fn chain_of(mut oracle: Oracle, position: u64, edits: &[Edit]) -> Oracle {
	oracle.chain(position, edits);
	oracle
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

async fn joined(manifold: &Service, room_id: &RoomId, first: &Prepared) -> Result<Chained> {
	let kind = StateEventType::from(MEMBER);
	let next = manifold
		.prepare_next(room_id, first, &kind, JOINER, 11)
		.await?;

	Ok(next.expect("the join prepares a version"))
}

/// Commits a write on its first poll.
///
/// The probe helpers arm their watchers before they poll the write, so its
/// commit notifies them.
fn executed(txn: Txn) -> impl Future<Output = Result> {
	lazy(|_| {
		txn.execute();

		Ok(())
	})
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
	let Prepared::New(chained) = prepared else {
		panic!("a new chain version is prepared: {prepared:?}");
	};

	*chained
}

fn walked() -> &'static RoomId { room_id!("!s:x") }
