//! A step that draws a chain write sets a cell, writes a full state, repeats
//! the tail, or writes a full state and a join together.
//!
//! Each mirrors its intended edits into the oracle at the handles it predicts,
//! and checks the prepared rows against the oracle's before staging them.

use std::{iter::once, sync::Arc};

use ruma::RoomId;
use tuwunel_core::{Result, implement};
use tuwunel_database::Txn;
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{MEMBER, META, Record, Shape, Step, Workload, cells, edited, state_at, succeeded};
use crate::{
	Services,
	rooms::{
		manifold::{
			Chained, Handles, Prepared, Staged,
			key::key_buf,
			tests::{
				oracle::{Edit, Oracle, cell},
				writer::{chain_of, executed},
			},
		},
		short::ShortStateHash,
		state::RoomMutexGuard,
	},
	test_utils::{WatchedRow, one_write},
};

/// Sets one event's cell on the chain, the event's row recording the tail and
/// the new version in the same write.
///
/// A room without state takes the event as its first version, and the event
/// keeps no row, as the create event.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn cell(self, cell: TypeStateKey, event: ShortEventId) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let tail = self.oracle.chain_at(u64::MAX);
	let position = self.next();
	let record = tail.map(|before| Record {
		writer: "a cell's",
		event,
		cell: cell.clone(),
		before,
		after: position,
	});

	let oracle = chain_of(self.oracle, position, &[(cell.clone(), Some(event))]);
	let state_lock = services.state.mutex.lock(&room_id).await;
	let (kind, state_key) = &cell;
	let prepared = services
		.manifold
		.prepare_cell(&room_id, kind, state_key, event)
		.await;

	let chained = chained(prepared, &oracle, position, at);
	let handles =
		committed(services, &room_id, at, [chained], record.as_ref(), &state_lock).await;

	drop(state_lock);

	assert_eq!(handles[..], [position], "{at}: the cell is staged at {position}");

	Self { oracle, ..self }.recorded_by(record)
}

/// Prepares the tail's state with edits as a full state and stages it.
///
/// Edits that leave the tail's state as it was keep the tail, and nothing is
/// staged.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn full(self, edits: Vec<Edit>) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let tail = self.tail();
	let state = edited(&self.oracle, tail, &edits);
	let kept = state == state_at(&self.oracle, tail);
	let position = self.next();
	let oracle = match kept {
		| true => self.oracle,
		| false => chain_of(self.oracle, position, &edits),
	};

	let state_lock = services.state.mutex.lock(&room_id).await;
	let prepared = services
		.manifold
		.prepare_full(&room_id, cells(&state))
		.await;

	if kept {
		assert!(
			is_kept(&prepared, tail),
			"{at}: the tail's own state keeps {tail}: {prepared:?}"
		);

		return Self { oracle, ..self };
	}

	let chained = chained(prepared, &oracle, position, at);
	let handles = committed(services, &room_id, at, [chained], None, &state_lock).await;

	drop(state_lock);

	assert_eq!(handles[..], [position], "{at}: the full state is staged at {position}");

	Self { oracle, ..self }
}

/// Prepares an event the tail already holds, or the tail's own state.
///
/// Either keeps the tail's handle and draws no count.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn repeat(self, present: Option<(TypeStateKey, ShortEventId)>) -> Self {
	let (services, at) = (self.services, self.at);
	let manifold = &services.manifold;
	let room_id = self.oracle.room_id();
	let tail = self.tail();
	let pending = services.globals.pending_count().end;
	let state_lock = services.state.mutex.lock(room_id).await;
	let prepared = match &present {
		| Some(((kind, state_key), event)) =>
			manifold
				.prepare_cell(room_id, kind, state_key, *event)
				.await,
		| None => {
			let state = state_at(&self.oracle, tail);

			manifold
				.prepare_full(room_id, cells(&state))
				.await
		},
	};

	drop(state_lock);

	assert!(
		is_kept(&prepared, tail),
		"{at}: a repeat of {present:?} keeps {tail}: {prepared:?}"
	);

	assert_eq!(services.globals.pending_count().end, pending, "{at}: a repeat draws no count");

	let shape = match present {
		| Some(_) => Shape::RepeatedCell,
		| None => Shape::RepeatedState,
	};

	self.seen(shape)
}

/// Prepares a full state, then a member's join over it, and stages both in one
/// write with the join's row.
///
/// A full state equal to the tail's keeps it, and the join alone is staged over
/// the tail.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn join(self, edits: Vec<Edit>, event: ShortEventId) -> Self {
	let (services, at) = (self.services, self.at);
	let manifold = &services.manifold;
	let room_id = self.oracle.room_id().to_owned();
	let tail = self.tail();
	let state = edited(&self.oracle, tail, &edits);
	let kept = state == state_at(&self.oracle, tail);
	let position = self.next();
	let (before, after) = match kept {
		| true => (tail, position),
		| false => (position, position.saturating_add(1)),
	};

	let joiner = cell(MEMBER, &format!("@j{event}"));
	let record = Record {
		writer: "a join's",
		event,
		cell: joiner.clone(),
		before,
		after,
	};

	let oracle = match kept {
		| true => self.oracle,
		| false => chain_of(self.oracle, position, &edits),
	};

	let oracle = chain_of(oracle, after, &[(joiner.clone(), Some(event))]);
	let state_lock = services.state.mutex.lock(&room_id).await;
	let prepared = manifold
		.prepare_full(&room_id, cells(&state))
		.await;

	let prepared = succeeded(prepared, format_args!("{at}: the join's full state"));
	let (kind, state_key) = &joiner;
	let second = manifold
		.prepare_next(&room_id, &prepared, kind, state_key, event)
		.await;

	let second = match second {
		| Ok(Some(second)) if second.changes() == oracle.rows(after) => second,
		| second => panic!("{at}: the join prepares its row at {after}: {second:?}"),
	};

	let first = match kept {
		| false => Some(chained(Ok(prepared), &oracle, position, at)),
		| true => {
			assert!(
				keeps(&prepared, tail),
				"{at}: the join's full state keeps {tail}: {prepared:?}"
			);

			None
		},
	};

	let versions = first.into_iter().chain(once(second));
	let handles = committed(services, &room_id, at, versions, Some(&record), &state_lock).await;

	drop(state_lock);

	let staged: Handles = [before, after]
		.into_iter()
		.filter(|&handle| handle != tail)
		.collect();

	assert_eq!(handles, staged, "{at}: the join stages its versions");

	let shape = match kept {
		| true => Shape::KeptJoin,
		| false => Shape::TwoVersionJoin,
	};

	Self { oracle, ..self }
		.recorded_by(Some(record))
		.seen(shape)
}

/// Stages chain versions with an event's row, if any, and commits them while a
/// probe checks that the first version's count is held.
///
/// The count is let go once the write is visible, and then retires.
async fn committed<Versions>(
	services: &Arc<Services>,
	room_id: &RoomId,
	at: Step,
	versions: Versions,
	record: Option<&Record>,
	state_lock: &RoomMutexGuard,
) -> Handles
where
	Versions: IntoIterator<Item = Chained, IntoIter: Send> + Send,
{
	let staged = services
		.manifold
		.stage_chain(services.db.txn(), room_id, versions, state_lock)
		.await;

	let (txn, Staged { handles, count }) = succeeded(staged, format_args!("{at}: the stage"));
	let txn = record
		.into_iter()
		.fold(txn, |txn, record| event_row(services, record, txn));

	let first = handles[0];
	let rows: [WatchedRow; 1] = [(META, key_buf(first))];
	let held = one_write(services, &rows, executed(txn), move |services| {
		!services.globals.count_retired(first)
	})
	.await;

	assert!(
		matches!(held.as_deref(), Ok([Some(true)])),
		"{at}: {first}'s count is held until its write commits: {held:?}"
	);

	drop(count);

	assert!(
		services.globals.count_retired(first),
		"{at}: {first}'s count retires once let go"
	);

	handles
}

fn event_row(services: &Services, record: &Record, txn: Txn) -> Txn {
	let Record { event, before, after, .. } = *record;

	services
		.state
		.stage_event_state(txn, event, before, Some(after))
}

fn chained(prepared: Result<Prepared>, oracle: &Oracle, position: u64, at: Step) -> Chained {
	match prepared {
		| Ok(Prepared { version: Some(chained), .. })
			if chained.changes() == oracle.rows(position) =>
			chained,
		| prepared => panic!("{at}: a version prepares its rows at {position}: {prepared:?}"),
	}
}

fn is_kept(prepared: &Result<Prepared>, tail: ShortStateHash) -> bool {
	prepared
		.as_ref()
		.is_ok_and(|prepared| keeps(prepared, tail))
}

fn keeps(prepared: &Prepared, tail: ShortStateHash) -> bool {
	prepared.tail == Some(tail) && prepared.version.is_none()
}
