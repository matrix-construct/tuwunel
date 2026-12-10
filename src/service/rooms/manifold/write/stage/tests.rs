use std::collections::BTreeMap;

use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, result::NotFound};
use tuwunel_database::Txn;

use super::Staged;
use crate::{
	Services,
	rooms::{
		manifold::{
			Chained, Prepared, Service,
			tests::{
				oracle::{Edit, Oracle, TYPES, cell, set},
				rows::store,
				writer::{assert_versions, point, position},
			},
		},
		state::RoomMutexGuard,
	},
	test_utils::fixture,
};

const MEMBER: &str = TYPES[0];
const JOINER: &str = "@j:x";
const T: &str = "t";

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

fn chain_of(mut oracle: Oracle, position: u64, edits: &[Edit]) -> Oracle {
	oracle.chain(position, edits);
	oracle
}

async fn joined(manifold: &Service, room_id: &RoomId, first: &Prepared) -> Result<Chained> {
	let kind = StateEventType::from(MEMBER);
	let next = manifold
		.prepare_next(room_id, first, &kind, JOINER, 11)
		.await?;

	Ok(next.expect("the join prepares a version"))
}

async fn pointer(services: &Services, room_id: &RoomId) -> Result<Option<u64>> {
	services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.present()
}

fn chained(prepared: Prepared) -> Chained {
	let Prepared::New(chained) = prepared else {
		panic!("a new chain version is prepared: {prepared:?}");
	};

	*chained
}
