use std::iter::once;

use ruma::{EventId, event_id, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, result::NotFound, utils::u64_from_bytes};
use tuwunel_database::KeyBuf;
use tuwunel_matrix::{ShortEventId, room::state::resolution::StateMap};

use super::{Staging, T, assert_staged, full, refused};
use crate::{
	Services,
	rooms::manifold::{
		At, Before, Derived,
		key::key_buf,
		tests::{
			oracle::{Edit, Oracle, set},
			rows::store,
			writer::{chain_of, expected_rows, point, position},
		},
		write::side::GroupKind,
	},
	test_utils::{ExpectedRow, WatchedRow, expected_at_write, fixture, one_write},
};

const MEMOS: &str = "eventid_resolvedstate";
const META: &str = "shortstatehash_statemeta";
const NO_STATE: &str = "an event's room has no state";

/// A derived state is grouped on the room's tail and staged with the event,
/// the event's replaced cell read from the state.
///
/// The tail's own state is the tail's version, and a derived state for a room
/// without state refuses the event.
#[tokio::test]
async fn a_derived_state_groups_on_the_tail() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!d:x");
	let older = position(services);
	let tail = position(services);
	let oracle = chain_of(Oracle::new(room_id), older, &[set(T, "a", 1), set(T, "b", 7)]);
	let oracle = chain_of(oracle, tail, &[set(T, "b", 2)]);

	store(manifold, &oracle)?;
	point(services, room_id, tail).await;

	let state_lock = services.state.mutex.lock(room_id).await;
	let state = state_of(&[set(T, "a", 1), set(T, "b", 5), set(T, "c", 6)]);
	let derived = Derived::State(&state);
	let t = StateEventType::from(T);
	let rows = [set(T, "b", 5), set(T, "c", 6)];
	let cases = [
		(Some((&t, "b")), Some(5), "the event's cell, changed from the tail's"),
		(Some((&t, "a")), Some(1), "the event's cell, in no change"),
		(None, None, "a non-state event"),
	];

	for (cell, replaced, case) in cases {
		let before = manifold
			.before_state(room_id, &derived, cell, None, &state_lock)
			.await;

		let expected = Staging {
			kind: GroupKind::New,
			anchor: tail,
			changes: &rows,
			prev_to_record: None,
			replaced,
			case,
		};

		assert_staged(&before, expected);
	}

	let own = state_of(&[set(T, "a", 1), set(T, "b", 2)]);
	let alias = manifold
		.before_state(room_id, &Derived::State(&own), Some((&t, "b")), None, &state_lock)
		.await;

	assert!(
		matches!(alias, Ok(Before::Committed(handle)) if handle == tail),
		"the tail's own state is the tail's version: {alias:?}"
	);

	drop(state_lock);

	let stateless = room_id!("!d:y");
	let state_lock = services.state.mutex.lock(stateless).await;
	let refusal = manifold
		.before_state(stateless, &derived, None, None, &state_lock)
		.await;

	assert!(
		refused(&refusal, NO_STATE),
		"a room without state refuses a derived state: {refusal:?}"
	);

	Ok(())
}

/// A derived state given a memo is written ahead of the event, the memo naming
/// its version in the same write.
///
/// The version's count is held until that write commits. The tail's own state
/// writes the memo alone, naming the tail, and a memo's hit writes nothing.
#[tokio::test]
async fn a_reusable_state_is_written_ahead_with_its_memo() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!m:x");
	let tail = position(services);
	let oracle = chain_of(Oracle::new(room_id), tail, &[set(T, "a", 1), set(T, "b", 2)]);

	store(manifold, &oracle)?;
	point(services, room_id, tail).await;

	let state_lock = services.state.mutex.lock(room_id).await;
	let early = services
		.globals
		.pending_count()
		.end
		.saturating_add(1);

	let rows: [WatchedRow; 1] = [(META, key_buf(early))];
	let state = state_of(&[set(T, "a", 1), set(T, "b", 8)]);
	let derived = Derived::State(&state);
	let memo = event_id!("$m0:x");
	let write = async {
		let before = manifold
			.before_state(room_id, &derived, None, Some(memo), &state_lock)
			.await;

		assert!(
			matches!(before, Ok(Before::Committed(handle)) if handle == early),
			"the group written ahead is committed: {before:?}"
		);

		Ok(())
	};

	let held =
		one_write(services, &rows, write, move |services| !services.globals.count_retired(early))
			.await?;

	assert_eq!(held, [Some(true)], "{early}'s count is held until its write commits");
	assert!(services.globals.count_retired(early), "{early}'s count retires after its write");

	let state = state_of(&[set(T, "a", 1), set(T, "b", 5), set(T, "c", 6)]);
	let memo = event_id!("$m1:x");
	let ahead = services
		.globals
		.pending_count()
		.end
		.saturating_add(1);

	let at = At::Side {
		group: ahead,
		position: ahead,
		anchor: tail,
	};

	let rows = [set(T, "b", 5), set(T, "c", 6)];
	let expected: Vec<_> = expected_rows(room_id, at, &rows)
		.into_iter()
		.chain(once(memo_row(memo, ahead)))
		.collect();

	let write = async {
		let before = manifold
			.before_state(room_id, &Derived::State(&state), None, Some(memo), &state_lock)
			.await;

		assert!(
			matches!(before, Ok(Before::Committed(handle)) if handle == ahead),
			"the group written ahead is committed: {before:?}"
		);

		Ok(())
	};

	let seen = expected_at_write(services, &expected, write).await?;

	assert_eq!(seen, vec![Some(true); expected.len()], "the group and its memo land together");
	assert!(services.globals.count_retired(ahead), "{ahead}'s count retires after its write");

	let held: StateMap<ShortEventId> = full(manifold, ahead).await?;

	assert_eq!(held, state, "{ahead} holds the derived state");

	let end = services.globals.pending_count().end;
	let own = state_of(&[set(T, "a", 1), set(T, "b", 2)]);
	let memo = event_id!("$m2:x");
	let expected = [memo_row(memo, tail)];
	let write = async {
		let alias = manifold
			.before_state(room_id, &Derived::State(&own), None, Some(memo), &state_lock)
			.await;

		assert!(
			matches!(alias, Ok(Before::Committed(handle)) if handle == tail),
			"the tail's own state is the tail's version: {alias:?}"
		);

		Ok(())
	};

	let seen = expected_at_write(services, &expected, write).await?;

	assert_eq!(seen, [Some(true)], "the alias's memo, naming the tail, lands in its write");
	assert_eq!(services.globals.pending_count().end, end, "an alias draws no count");

	let memo = event_id!("$m3:x");
	let hit = manifold
		.before_state(room_id, &Derived::Handle(tail), None, Some(memo), &state_lock)
		.await;

	assert!(
		matches!(hit, Ok(Before::Committed(handle)) if handle == tail),
		"a memo's hit is committed: {hit:?}"
	);

	assert_eq!(memo_of(services, memo).await?, None, "a memo's hit writes no memo");

	Ok(())
}

fn state_of(edits: &[Edit]) -> StateMap<ShortEventId> {
	edits
		.iter()
		.filter_map(|(cell, event)| event.map(|event| (cell.clone(), event)))
		.collect()
}

fn memo_row(memo: &EventId, handle: u64) -> ExpectedRow {
	(MEMOS, KeyBuf::from_slice(memo.as_bytes()), Some(handle.to_be_bytes().to_vec()))
}

async fn memo_of(services: &Services, memo: &EventId) -> Result<Option<u64>> {
	services.db[MEMOS]
		.get(memo)
		.await
		.present()?
		.map(|value| u64_from_bytes(&value))
		.transpose()
}
