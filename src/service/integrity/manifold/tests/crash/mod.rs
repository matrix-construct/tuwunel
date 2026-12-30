//! A crash at each write of the state writers leaves a store the walk finds
//! clean.
//!
//! Each phase but the last ends the process at one write, holding a cork as a
//! caller of the writers does, so the write stays unflushed until the crash
//! decides: lost before the flush, durable after it with every earlier write.
//! The writes are a chain version with its event's record, a group's
//! continuation with its tail row, a chain version after a memo's own write,
//! and a prev's record with the side version it names. Each later phase walks
//! the reopened store before writing and checks which writes survived the
//! previous crash.

use std::{iter::once, sync::Arc};

use futures::{StreamExt, TryFutureExt, TryStreamExt, future::ready};
use ruma::{EventId, RoomId, event_id, room_id};
use tuwunel_core::{
	Result,
	result::NotFound,
	utils::{IterStream, TryReadyExt, u64_from_bytes},
};
use tuwunel_database::{Interfix, KeyBuf, Txn, serialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey, room::state::resolution::StateMap};

use super::{config, counts, found, store_event, store_events};
use crate::{
	Services,
	globals::Permit,
	integrity::manifold::{events::EVENT_ROWS, rows::POINTER, versions::META},
	rooms::{
		manifold::{
			Before, Change, Derived, Prev, Staged, Version,
			meta::{Key, Kind, Meta, decode_tail},
			tests::property::Workload,
		},
		state::RoomMutexGuard,
	},
	test_utils::{Crash, WatchedRow, crash_at_write, phased_fixture},
};

const MEMOS: &str = "eventid_resolvedstate";

#[tokio::test]
async fn each_crash_between_writes_leaves_a_clean_walk() -> Result {
	let Some((phase, fixture)) = phased_fixture(7, |_| config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let phase = u64::try_from(phase)?;

	if let Some(crashed) = phase.checked_sub(1) {
		survived(services, crashed).await?;
	}

	match phase {
		| 0 => seeded(services).await,
		| 1 => chained(services, 1, Crash::After).await,
		| 2 => continued(services, 2, Crash::Before).await,
		| 3 => continued(services, 3, Crash::After).await,
		| 4 => memoed(services, Crash::Before).await,
		| 5 => recorded(services, Crash::After).await,
		| _ => Ok(()),
	}
}

/// Walks the reopened store and checks what survived the given phase's crash.
///
/// A lost chain write leaves its event no row; a durable one leaves a
/// seventeen-byte row. A lost continuation leaves its group with no tail row;
/// a durable one is its group's tail. The prev's eight-byte row grows to
/// seventeen bytes when its write is durable.
async fn survived(services: &Services, phase: u64) -> Result {
	assert_eq!(
		counts(services).await,
		found([]),
		"phase {phase}'s crash leaves no fault the walk names"
	);

	match phase {
		| 0 | 4 => assert_eq!(
			row_len(services, armed(phase)).await,
			Ok(None),
			"phase {phase}'s chain write, lost before its flush, left its event no row"
		),
		| 1 | 5 => assert_eq!(
			row_len(services, armed(phase)).await,
			Ok(Some(17)),
			"phase {phase}'s write, kept after its flush, recorded its event's after-state"
		),
		| 2 => continuation_lost(services).await?,
		| 3 => continuation_kept(services).await?,
		| _ => {},
	}

	if phase == 4 {
		let memo = services.db[MEMOS]
			.get(memo_id())
			.await
			.present()
			.map(|memo| memo.is_some())
			.map_err(|error| error.to_string());

		assert_eq!(memo, Ok(true), "phase 4's memo, its own earlier write, is durable");
	}

	Ok(())
}

/// Checks that phase 2's continuation was lost whole.
///
/// Its group, written before it, is the newest version and has no tail row.
async fn continuation_lost(services: &Services) -> Result {
	let newest = newest(services).await?;

	let Some((group, Kind::Side { group: of, .. })) = newest else {
		panic!("phase 2's one-version group is the newest version: {newest:?}");
	};

	assert_eq!(of, group, "phase 2's newest version starts its own group");

	let tail = services.db[META]
		.get(&serialize_key((group, Interfix))?)
		.await
		.present()
		.map(|tail| tail.is_some())
		.map_err(|error| error.to_string());

	assert_eq!(
		tail,
		Ok(false),
		"phase 2's continuation, lost before its flush, left no tail row"
	);

	Ok(())
}

/// Checks that phase 3's continuation was kept whole.
///
/// It is the newest version, its group's tail row names it, and it reads the
/// cell it set.
async fn continuation_kept(services: &Services) -> Result {
	let newest = newest(services).await?;
	let Some((position, Kind::Side { group, .. })) = newest else {
		panic!("phase 3's continuation is the newest version: {newest:?}");
	};

	let tail = services.db[META]
		.get(&serialize_key((group, Interfix))?)
		.await
		.and_then(|tail| decode_tail(&tail))
		.map_err(|error| error.to_string());

	assert_eq!(tail, Ok(position), "phase 3's continuation is its group's tail");

	let version = services
		.manifold
		.resolve(position)
		.await?
		.expect("the continuation resolves");

	let (kind, state_key) = topic(3);
	let event = services
		.manifold
		.version_get(&version, &kind, &state_key)
		.await
		.map_err(|error| error.to_string());

	assert_eq!(event, Ok(Some(armed(3))), "phase 3's continuation reads its cell");

	Ok(())
}

async fn newest(services: &Services) -> Result<Option<(u64, Kind)>> {
	services.db[META]
		.raw_stream()
		.ready_try_filter_map(|(key, value)| match Key::decode(key)? {
			| Key::Version(position) => Ok(Some((position, Meta::decode(value)?.kind))),
			| Key::Tail(_) => Ok(None),
		})
		.try_fold(None, |_, version| ready(Ok(Some(version))))
		.await
}

/// Writes a seeded history, then crashes a chain version's write before its
/// flush.
///
/// The history gives the later phases a room with chain versions, groups and
/// records to write over.
async fn seeded(services: &Arc<Services>) -> Result {
	let workload = Box::pin(Workload::new(services, room(), 33)).await;
	let workload = Box::pin(workload.run(30)).await;

	store_events(services, workload.oracle());
	chained(services, 0, Crash::Before).await
}

/// Crashes a chain version's write, which records the version on its event's
/// row.
///
/// The pointer, the version's rows and the event's record share one write, so
/// the crash keeps all of them or none.
async fn chained(services: &Services, phase: u64, crash: Crash) -> Result {
	let event = armed(phase);
	let cell = topic(phase);

	stored(services, event, &cell);

	let state_lock = services.state.mutex.lock(room()).await;
	let rows = [(POINTER, KeyBuf::from_slice(room().as_bytes()))];
	let stage = chain_staged(services, &cell, event, &state_lock);

	crashed(services, &rows, crash, stage).await
}

/// Crashes a group's continuation, which sets the group's tail row, over a
/// one-version group written whole before it.
///
/// The tail row and the continuation's rows share one write, so after recovery
/// the group's tail is either its own id or the continuation's position.
async fn continued(services: &Services, phase: u64, crash: Crash) -> Result {
	let (first, event) = (set_up(phase), armed(phase));
	let cell = topic(phase);

	stored(services, first, &cell);
	stored(services, event, &cell);

	let state_lock = services.state.mutex.lock(room()).await;
	let tail = pointer(services).await?;
	let state = edited(services, tail, &cell, first).await?;
	let grouped = services
		.manifold
		.prepare_group(room(), tail, state.iter().map(|(cell, event)| (cell, *event)))
		.await?
		.expect("a changed state groups a version");

	let (txn, group, count) = services
		.manifold
		.stage_group(services.db.txn(), grouped);

	txn.execute();
	drop(count);

	let version = services
		.manifold
		.resolve(group)
		.await?
		.expect("the group resolves");

	let rows = [(META, serialize_key((group, Interfix))?)];
	let stage = continuation_staged(services, &version, (cell, Some(event)), &state_lock);

	crashed(services, &rows, crash, stage).await
}

/// Crashes a chain version's write after a memo's write of its own, which
/// stays.
///
/// The memo's group and the memo commit in their own write before the chain
/// write starts, so its loss leaves them.
async fn memoed(services: &Services, crash: Crash) -> Result {
	let (memo, event) = (set_up(4), armed(4));
	let (memo_cell, cell) = (topic(14), topic(4));

	stored(services, memo, &memo_cell);
	stored(services, event, &cell);

	let state_lock = services.state.mutex.lock(room()).await;
	let tail = pointer(services).await?;
	let state = edited(services, tail, &memo_cell, memo).await?;
	let before = services
		.manifold
		.before_state(room(), &Derived::State(&state), None, Some(memo_id()), &state_lock)
		.await?;

	assert!(
		matches!(before, Before::Committed(_)),
		"a memo's state commits in its own write"
	);

	let rows = [(POINTER, KeyBuf::from_slice(room().as_bytes()))];
	let stage = chain_staged(services, &cell, event, &state_lock);

	crashed(services, &rows, crash, stage).await
}

/// Crashes the write settling an event's before-state over a prev, which
/// records the prev's after-state on its row.
///
/// The prev's row first records only its before-state, durably, so the crash
/// leaves it eight bytes or seventeen.
async fn recorded(services: &Services, crash: Crash) -> Result {
	let event = armed(5);
	let cell = topic(5);

	stored(services, event, &cell);

	let state_lock = services.state.mutex.lock(room()).await;
	let tail = pointer(services).await?;

	services
		.state
		.stage_event_state(services.db.txn(), event, tail, None)
		.execute();

	let prev = Prev { event, cell, base: tail, after: None };
	let rows = [(EVENT_ROWS, KeyBuf::from_slice(&event.to_be_bytes()))];
	let stage = prev_staged(services, &prev, &state_lock);

	crashed(services, &rows, crash, stage).await
}

/// Prepares and stages a chain version setting `cell` to `event`.
///
/// The same write records the tail and the new version on the event's row.
async fn chain_staged(
	services: &Services,
	(kind, state_key): &TypeStateKey,
	event: ShortEventId,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, Staged)> {
	let tail = pointer(services).await?;
	let prepared = services
		.manifold
		.prepare_cell(room(), kind, state_key, event)
		.await?;

	let version = prepared
		.version
		.expect("a new event's cell prepares a new version");

	let (txn, staged) = services
		.manifold
		.stage_chain(services.db.txn(), room(), once(version), state_lock)
		.await?;

	let txn = services
		.state
		.stage_event_state(txn, event, tail, Some(staged.handles[0]));

	Ok((txn, staged))
}

async fn continuation_staged(
	services: &Services,
	version: &Version,
	change: Change,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, Permit)> {
	let grouped = services
		.manifold
		.prepare_branch(version, change, state_lock)
		.await?;

	let (txn, _, count) = services
		.manifold
		.stage_group(services.db.txn(), grouped);

	Ok((txn, count))
}

/// Settles an event's before-state over a new prev and stages it.
///
/// The prev's record of its after-state rides the same write as the side
/// version it names.
async fn prev_staged(
	services: &Services,
	prev: &Prev,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, Option<Permit>)> {
	let before = services
		.manifold
		.before_state(room(), &Derived::Prev(prev), None, None, state_lock)
		.await?;

	assert!(
		matches!(before, Before::Staged { prev_to_record: Some(_), .. }),
		"a new prev's before-state is staged with its record: {before:?}"
	);

	let (txn, _, count) = services
		.manifold
		.stage_before_state(services.db.txn(), before);

	Ok((txn, count))
}

/// Stages a write and runs it with an exit armed on `rows`, under a cork.
///
/// Staging runs inside the armed window, so a writer splitting its write
/// commits each part under the cork, where the crash decides it. The count the
/// staging draws stays held until the write commits, as a writer's does.
async fn crashed<Stage, Held>(
	services: &Services,
	rows: &[WatchedRow],
	crash: Crash,
	stage: Stage,
) -> Result
where
	Stage: Future<Output = Result<(Txn, Held)>> + Send,
	Held: Send,
{
	let cork = services.db.cork();
	let write = stage.map_ok(|(txn, held)| {
		txn.execute();
		drop(held);
	});

	let crashed = crash_at_write(services, rows, crash, write).await;

	drop(cork);
	crashed
}

async fn edited(
	services: &Services,
	handle: u64,
	cell: &TypeStateKey,
	event: ShortEventId,
) -> Result<StateMap<ShortEventId>> {
	let version = services
		.manifold
		.resolve(handle)
		.await?
		.expect("the version resolves");

	services
		.manifold
		.version_full(&version)
		.chain(once((cell.clone(), event)).try_stream())
		.try_collect()
		.await
}

async fn pointer(services: &Services) -> Result<u64> {
	let pointer = services.db[POINTER]
		.get(room().as_bytes())
		.await?;

	u64_from_bytes(&pointer)
}

async fn row_len(services: &Services, event: ShortEventId) -> Result<Option<usize>, String> {
	services.db[EVENT_ROWS]
		.get(&event.to_be_bytes())
		.await
		.present()
		.map(|row| row.map(|row| row.len()))
		.map_err(|error| error.to_string())
}

fn stored(services: &Services, event: ShortEventId, (kind, state_key): &TypeStateKey) {
	store_event(services, event, room(), &kind.to_cow_str(), Some(state_key));
}

// The event of the write a phase crashes.
fn armed(phase: u64) -> ShortEventId { 900_000_u64.saturating_add(phase) }

// An event a phase writes durably before its crash.
fn set_up(phase: u64) -> ShortEventId { 910_000_u64.saturating_add(phase) }

fn topic(phase: u64) -> TypeStateKey { ("m.room.topic".into(), format!("c{phase}").into()) }

fn room() -> &'static RoomId { room_id!("!c:x") }

fn memo_id() -> &'static EventId { event_id!("$memo:x") }
