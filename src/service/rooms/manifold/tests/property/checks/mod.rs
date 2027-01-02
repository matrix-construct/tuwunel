//! A workload checks the store against its oracle after each step and once at
//! its end.
//!
//! A step's checks read what the step could have changed; the final check
//! reads everything once.

use std::iter::once;

use futures::TryStreamExt;
use ruma::events::StateEventType;
use tuwunel_core::{Result, implement, itertools::Itertools, utils::result::NotFound};
use tuwunel_database::Interfix;

use super::{META, Picks, Record, Workload, nth, succeeded};
use crate::rooms::{
	manifold::{
		key::{encoded_cmp, key_buf},
		meta::{Kind, TailKey, decode_tail},
		tests::{
			oracle::{Oracle, STATE_KEYS, TYPES},
			writer::version,
		},
	},
	state::event_row::State as EventState,
};

const EVENT_ROWS: &str = "shorteventid_shortstatehash";

/// Checks the store after a step.
///
/// Every version resolves and reads its full state, the versions minted after
/// `last` and one drawn from those before read every type and cell, one drawn
/// pair's deltas match, and every record holds. The pointer moved from `tail` only
/// if a chain version was staged, and the room's current state is its version.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn checked(&self, tail: u64, last: u64, Picks { other, from, to }: Picks) {
	let oracle = &self.oracle;

	for handle in oracle.handles() {
		self.stored(handle).await;
	}

	let older = oracle
		.handles()
		.take_while(|&handle| handle <= last)
		.count();

	let minted = oracle.handles().skip(older);
	let all = oracle.handles().count();

	for handle in minted.chain(once(picked(oracle, other, older))) {
		self.cells_match(handle).await;
	}

	self.deltas_match(picked(oracle, from, all), picked(oracle, to, all))
		.await;

	self.pointer_matches_step(tail, last).await;
	self.current_matches().await;

	for record in &self.records {
		self.record_holds(record).await;
	}
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn stored(&self, handle: u64) {
	let (manifold, at) = (&self.services.manifold, self.at);
	let expected = version(&self.oracle, handle);
	let resolved = manifold.resolve(handle).await;

	assert!(
		matches!(&resolved, Ok(Some(stored)) if *stored == expected),
		"{at}: {handle} resolves as {expected:?}, not {resolved:?}"
	);

	let full: Result<Vec<_>> = manifold
		.version_full(&expected)
		.try_collect()
		.await;

	assert_eq!(
		succeeded(full, format_args!("{at}: {handle}'s full read")),
		self.oracle.full(handle),
		"{at}: {handle}'s full state"
	);
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn cells_match(&self, handle: u64) {
	let (manifold, at) = (&self.services.manifold, self.at);
	let version = version(&self.oracle, handle);

	for kind in TYPES {
		let read: Result<Vec<_>> = manifold
			.version_type(&version, &StateEventType::from(kind))
			.try_collect()
			.await;

		assert_eq!(
			succeeded(read, format_args!("{at}: {handle}'s {kind} read")),
			self.oracle.of_type(handle, kind),
			"{at}: {handle}'s {kind} cells"
		);
	}

	for (kind, state_key) in TYPES.into_iter().cartesian_product(STATE_KEYS) {
		let read = manifold
			.version_get(&version, &StateEventType::from(kind), state_key)
			.await;

		assert_eq!(
			succeeded(read, format_args!("{at}: {handle}'s {kind} {state_key:?} read")),
			self.oracle.get(handle, kind, state_key),
			"{at}: {handle} reads {kind} {state_key:?}"
		);
	}
}

/// Checks the delta between two versions, through the index and by one scan.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn deltas_match(&self, from: u64, to: u64) {
	let (manifold, at) = (&self.services.manifold, self.at);
	let (from_version, to_version) = (version(&self.oracle, from), version(&self.oracle, to));
	let expected = self.oracle.delta(from, to);
	let indexed: Result<Vec<_>> = manifold
		.delta(&from_version, &to_version)
		.try_collect()
		.await;

	assert_eq!(
		succeeded(indexed, format_args!("{at}: the delta from {from} to {to}")),
		expected,
		"{at}: the delta from {from} to {to}"
	);

	let scanned: Result<Vec<_>> = manifold
		.delta_scan(&from_version, &to_version)
		.try_collect()
		.await;

	assert_eq!(
		succeeded(scanned, format_args!("{at}: the scan from {from} to {to}")),
		expected,
		"{at}: the scan from {from} to {to}"
	);
}

/// Checks that the pointer names the chain's tail.
///
/// It rises past the step's first tail when the step staged a chain version,
/// and stays put otherwise.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn pointer_matches_step(&self, before: u64, last: u64) {
	let (at, oracle) = (self.at, &self.oracle);
	let pointer = self.pointer().await;
	let chained = oracle
		.handles()
		.filter(|&handle| handle > last)
		.any(|handle| oracle.kind(handle) == Kind::Chain);

	assert_eq!(pointer, self.tail(), "{at}: the pointer names the chain's tail");

	let moved_as_expected = match chained {
		| true => pointer > before,
		| false => pointer == before,
	};

	assert!(
		moved_as_expected,
		"{at}: the pointer moved from {before} to {pointer}, a chain stage {chained}"
	);
}

/// Checks the room's first version as a step checks the versions it mints.
///
/// The first version has no step of its own, and no version before it for a
/// step's other draws.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn first_checked(&self) {
	let (at, first) = (self.at, self.tail());

	self.stored(first).await;
	self.cells_match(first).await;

	assert_eq!(self.pointer().await, first, "{at}: the pointer names the first version");

	self.current_matches().await;
}

/// Checks that the room's current state names the pointer's version and holds its
/// cells.
///
/// The cells are compared in a version's order, which the current state's keys do
/// not keep.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
#[tracing::instrument(level = "trace", skip_all)]
async fn current_matches(&self) {
	let at = self.at;
	let pointer = self.pointer().await;
	let current = self
		.services
		.manifold
		.current_full(self.oracle.room_id())
		.await;

	let (version, cells) = succeeded(current, format_args!("{at}: the current state's read"))
		.expect("a room with a pointer has current state");

	let cells: Result<Vec<_>> = cells.try_collect().await;
	let cells = succeeded(cells, format_args!("{at}: the current state's cells"))
		.into_iter()
		.sorted_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.collect_vec();

	assert_eq!(version, pointer, "{at}: the current state is the pointer's version");
	assert_eq!(cells, self.oracle.full(pointer), "{at}: the current state at {pointer}");
}

/// Checks that an event's row records both its states.
///
/// Its after-state holds the event, and the delta from its before-state is the
/// event's cell alone, or nothing when the two handles are equal.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn record_holds(&self, Record { writer, event, cell, before, after }: &Record) {
	let (services, at) = (self.services, self.at);
	let row = services.db[EVENT_ROWS]
		.get(&event.to_be_bytes())
		.await;

	let row = succeeded(row, format_args!("{at}: {writer} row for {event}"));
	let expected = EventState { before: *before, after: Some(*after) }.encode();

	assert_eq!(*row, *expected, "{at}: {writer} row for {event} records {before} and {after}");

	let (kind, state_key) = cell;
	let after_version = version(&self.oracle, *after);
	let held = services
		.manifold
		.version_get(&after_version, kind, state_key)
		.await;

	assert_eq!(
		succeeded(held, format_args!("{at}: {writer} event {event}'s cell at {after}")),
		Some(*event),
		"{at}: {after} holds {writer} event {event}"
	);

	let changed: Result<Vec<_>> = services
		.manifold
		.delta(&version(&self.oracle, *before), &after_version)
		.try_collect()
		.await;

	let expected = before
		.ne(after)
		.then(|| (cell.clone(), Some(*event)))
		.into_iter()
		.collect_vec();

	assert_eq!(
		succeeded(changed, format_args!("{at}: {writer} row for {event}, its delta")),
		expected,
		"{at}: {writer} row for {event}: {before} to {after} changes its cell alone"
	);
}

/// Checks a handle's tail row.
///
/// A continued group's row names its newest version; any other handle, a group
/// never continued included, has none.
#[implement(Workload, generics = "<'a>", params = "<'a>")]
pub(super) async fn tail_matches(&self, handle: u64) {
	let at = self.at;
	let key = key_buf::<TailKey>((handle, Interfix));
	let row = self.services.db[META].get(&key).await.present();
	let tail = succeeded(row, format_args!("{at}: {handle}'s tail row"))
		.map(|row| decode_tail(&row))
		.transpose();

	let expected = self
		.oracle
		.tails()
		.find_map(|(of, tail)| of.eq(&handle).then_some(tail));

	assert_eq!(
		succeeded(tail, format_args!("{at}: {handle}'s tail")),
		expected,
		"{at}: {handle}'s tail row"
	);
}

#[implement(Workload, generics = "<'a>", params = "<'a>")]
async fn pointer(&self) -> u64 {
	let at = self.at;
	let pointer = self
		.services
		.state
		.get_room_shortstatehash(self.oracle.room_id())
		.await;

	succeeded(pointer, format_args!("{at}: the pointer's read"))
}

/// Picks one of the oracle's first `among` handles by a raw draw.
fn picked(oracle: &Oracle, drawn: u64, among: usize) -> u64 {
	let count = u64::try_from(among).expect("a handle count fits in u64");
	let index = drawn
		.checked_rem(count)
		.and_then(|index| usize::try_from(index).ok())
		.expect("the oracle holds a version before the step");

	nth(oracle.handles(), index)
}
