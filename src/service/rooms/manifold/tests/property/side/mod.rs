//! A step that draws a side write groups a state, writes a memo, branches a
//! cell, or settles a before-state over a prev.
//!
//! Each mirrors its intended edits into the oracle at the handle it predicts,
//! and checks the prepared rows against the oracle's before staging them.

use std::slice::from_ref;

use ruma::{EventId, OwnedEventId};
use tuwunel_core::{Result, implement, utils::u64_from_bytes};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Record, Shape, Step, Workload, cells, edited, succeeded};
use crate::{
	Services,
	rooms::manifold::{
		Before, Derived, Grouped, Prev,
		tests::{
			oracle::{Edit, Oracle},
			with_side,
			writer::version,
		},
	},
};

const MEMOS: &str = "eventid_resolvedstate";

/// Groups a chain version's state with edits on it.
///
/// A state equal to the anchor's is the anchor's version, and nothing is
/// minted.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn group(self, anchor: u64, edits: Vec<Edit>) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let state = edited(&self.oracle, anchor, &edits);
	let position = self.next();
	let (oracle, handle) = with_side(self.oracle, position, anchor, &edits);
	let prepared = services
		.manifold
		.prepare_group(&room_id, anchor, cells(&state))
		.await;

	if handle == anchor {
		assert!(
			matches!(prepared, Ok(None)),
			"{at}: {anchor}'s own state groups nothing: {prepared:?}"
		);

		return Self { oracle, ..self }.seen(Shape::GroupAlias);
	}

	let grouped = grouped(prepared, &oracle, position, at);

	commit_group(services, at, grouped, position);

	Self { oracle, ..self }
}

/// Settles a derived state on the tail with a memo.
///
/// The write ahead stores the group with the memo naming it, or the memo alone
/// naming the tail when the state is the tail's.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn memo(self, edits: Vec<Edit>, memo: OwnedEventId) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let tail = self.tail();
	let state = edited(&self.oracle, tail, &edits);
	let position = self.next();
	let (oracle, handle) = with_side(self.oracle, position, tail, &edits);
	let state_lock = services.state.mutex.lock(&room_id).await;
	let before = services
		.manifold
		.before_state(&room_id, &Derived::State(&state), None, Some(&memo), &state_lock)
		.await;

	drop(state_lock);

	assert!(
		matches!(before, Ok(Before::Committed(committed)) if committed == handle),
		"{at}: the memo's state is {handle}: {before:?}"
	);

	assert_eq!(
		memo_of(services, &memo, at).await,
		handle,
		"{at}: the memo {memo} names {handle}"
	);

	let shape = match handle == tail {
		| true => Shape::MemoAlias,
		| false => Shape::Memo,
	};

	Self { oracle, ..self }.seen(shape)
}

/// Sets a new event's cell over any version as a side version.
///
/// Over a chain version it opens a group, over a group's tail it continues the
/// group, and over any other side version it opens a group restating the
/// version's rows.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn branch(self, base: u64, cell: TypeStateKey, event: ShortEventId) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let version = version(&self.oracle, base);
	let position = self.next();
	let change = (cell, Some(event));
	let (oracle, handle) = with_side(self.oracle, position, base, from_ref(&change));

	assert_eq!(handle, position, "{at}: a new event over {base} mints {position}");

	let state_lock = services.state.mutex.lock(&room_id).await;
	let prepared = services
		.manifold
		.prepare_branch(&version, change, &state_lock)
		.await;

	let grouped = grouped(prepared.map(Some), &oracle, position, at);

	commit_group(services, at, grouped, position);
	drop(state_lock);

	Self { oracle, ..self }
}

/// Settles an event's before-state over a new prev.
///
/// The prev's cell is set over the prev's before-state as a side version, and
/// the same write records that version on the prev's row.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn prev(self, prev: Prev, incoming: TypeStateKey) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id().to_owned();
	let Prev { event, base, .. } = prev;

	services
		.state
		.stage_event_state(services.db.txn(), event, base, None)
		.execute();

	let position = self.next();
	let change = (prev.cell.clone(), Some(event));
	let (oracle, handle) = with_side(self.oracle, position, base, &[change]);

	assert_eq!(handle, position, "{at}: the prev {event} over {base} mints {position}");

	let (kind, state_key) = &incoming;
	let replaced = oracle.get(position, &kind.to_cow_str(), state_key);
	let state_lock = services.state.mutex.lock(&room_id).await;
	let before = services
		.manifold
		.before_state(&room_id, &Derived::Prev(&prev), Some((kind, state_key)), None, &state_lock)
		.await;

	assert_staged(&before, oracle.rows(position), (event, base), replaced, at);

	let before = succeeded(before, format_args!("{at}: the prev's before-state"));
	let (txn, handle, count) = services
		.manifold
		.stage_before_state(services.db.txn(), before);

	txn.execute();
	drop(count);
	drop(state_lock);

	assert_eq!(handle, position, "{at}: the prev's version is staged at {position}");

	let record = Record {
		writer: "a prev's",
		event,
		cell: prev.cell,
		before: base,
		after: position,
	};

	Self { oracle, ..self }.recorded_by(Some(record))
}

/// Settles an event's before-state over a prev whose row records its
/// after-state.
///
/// The prev is passed with no after-state, so only the row read under the lock
/// can find the record; it answers, and no count is drawn.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn recorded(self, record: Record) -> Self {
	let (services, at) = (self.services, self.at);
	let room_id = self.oracle.room_id();
	let Record { event, before, after, .. } = record;
	let pending = services.globals.pending_count().end;
	let prev = Prev {
		event,
		cell: record.cell,
		base: before,
		after: None,
	};

	let state_lock = services.state.mutex.lock(room_id).await;
	let answer = services
		.manifold
		.before_state(room_id, &Derived::Prev(&prev), None, None, &state_lock)
		.await;

	drop(state_lock);

	assert!(
		matches!(answer, Ok(Before::Committed(handle)) if handle == after),
		"{at}: the prev {event}'s record answers {after}: {answer:?}"
	);

	assert_eq!(
		services.globals.pending_count().end,
		pending,
		"{at}: a recorded prev draws no count"
	);

	self.seen(Shape::Recorded)
}

/// Stages a side version in a write of its own and commits it.
///
/// The count is let go only once the write commits, so a reader following the
/// retired frontier never passes the version before its rows are visible.
fn commit_group(services: &Services, at: Step, grouped: Grouped, position: u64) {
	let (txn, handle, count) = services
		.manifold
		.stage_group(services.db.txn(), grouped);

	txn.execute();
	drop(count);

	assert_eq!(handle, position, "{at}: the side version is staged at {position}");
}

fn grouped(
	prepared: Result<Option<Grouped>>,
	oracle: &Oracle,
	position: u64,
	at: Step,
) -> Grouped {
	let (rows, placed) = (oracle.rows(position), oracle.at(position));

	match prepared {
		| Ok(Some(grouped)) if grouped.changes() == rows => grouped,
		| prepared =>
			panic!("{at}: a side version prepares the rows {rows:?} at {placed:?}: {prepared:?}"),
	}
}

fn assert_staged(
	before: &Result<Before>,
	rows: &[Edit],
	record: (ShortEventId, u64),
	replaced: Option<ShortEventId>,
	at: Step,
) {
	let Ok(Before::Staged {
		grouped,
		prev_to_record,
		replaced: staged_replaced,
	}) = before
	else {
		panic!("{at}: a new prev's before-state is staged: {before:?}");
	};

	assert_eq!(grouped.changes(), rows, "{at}: the prev's version's rows");
	assert_eq!(*prev_to_record, Some(record), "{at}: the prev's record");
	assert_eq!(*staged_replaced, replaced, "{at}: the incoming event's replaced cell");
}

async fn memo_of(services: &Services, memo: &EventId, at: Step) -> u64 {
	let row = services.db[MEMOS].get(memo).await;
	let row = succeeded(row, format_args!("{at}: the memo {memo}'s row"));

	succeeded(u64_from_bytes(&row), format_args!("{at}: the memo {memo}'s handle"))
}
