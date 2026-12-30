use std::sync::Arc;

use ruma::{OwnedEventId, RoomVersionId, event_id, events::StateEventType, room_id};
use tuwunel_core::Result;
use tuwunel_matrix::{EventTypeExt, pdu::PrevEvents};

use super::{
	Fallback, Inputs, LiveState, StateIds, StateLocalCounters, Walk, WalkAttempt, WalkMode,
	WalkOutcome,
};

#[test]
fn settled_walks_partition_into_one_outcome() {
	let counters = Arc::new(StateLocalCounters::default());

	WalkAttempt::start(counters.clone()).settle(WalkOutcome::Resolved, 2);

	for fallback in [
		Fallback::Absent,
		Fallback::Ceiling,
		Fallback::AuthMissing,
		Fallback::AllCommitted,
		Fallback::Entries,
		Fallback::Canary,
		Fallback::CreateMismatch,
		Fallback::Unevaluable,
		Fallback::Error,
	] {
		WalkAttempt::start(counters.clone()).settle(WalkOutcome::Fallback(fallback), 1);
	}

	WalkAttempt::start(counters.clone()).settle(WalkOutcome::Failure, 3);
	drop(WalkAttempt::start(counters.clone()));

	let metrics = counters.snapshot();
	let fallbacks = [
		metrics.fallback_absent,
		metrics.fallback_ceiling,
		metrics.fallback_auth_missing,
		metrics.fallback_all_committed,
		metrics.fallback_entries,
		metrics.fallback_canary,
		metrics.fallback_create_mismatch,
		metrics.fallback_unevaluable,
		metrics.fallback_error,
	];

	let fallback_total: u64 = fallbacks.into_iter().sum();

	assert_eq!(metrics.walk_resolved, 1);
	assert_eq!(fallbacks, [1; 9]);
	assert_eq!(metrics.walk_failures, 2);
	assert_eq!(metrics.gate_denials, 14);
	assert_eq!(
		metrics.walk_attempts,
		metrics.walk_resolved + fallback_total + metrics.walk_failures
	);
}

/// A walk gives up before its live maps hold more bytes than its ceiling.
///
/// Four entries with long keys pass a ceiling that ten with short keys stay far
/// below.
#[test]
fn a_walk_bounds_the_bytes_its_live_states_hold() -> Result {
	let (mut walk, [a, b]) = walk()?;

	assert!(walk.retain(a, live(10, 1)), "ten short keys pass the ceiling");
	assert!(!walk.retain(b, live(4, 8 * 1024)), "four long keys stay below the ceiling");
	assert!(matches!(walk.fallback, Some(Fallback::Entries)), "the walk did not fall back");

	Ok(())
}

#[test]
fn a_released_state_frees_its_bytes() -> Result {
	let (mut walk, [a, b]) = walk()?;
	let next = live(1, 10 * 1024);
	let bytes = next.bytes;

	walk.frontier.insert(a.clone(), 1);

	assert!(walk.retain(a.clone(), live(1, 10 * 1024)), "one long key passes the ceiling");

	walk.release(&[a]);

	assert_eq!(walk.live_bytes, 0, "the released map still counts");
	assert!(walk.retain(b, next), "the released map still holds its bytes");
	assert_eq!(walk.live_bytes, bytes, "the walk counts other bytes than its map's");

	Ok(())
}

#[test]
fn a_live_state_counts_its_keys_text() {
	let entry = |event_type: &str, state_key: &str| {
		let key = StateEventType::from(event_type).with_state_key(state_key);

		LiveState::from(StateIds::from([(key, event_id!("$a").to_owned())])).bytes
	};

	let base = entry("t", "k");

	assert_eq!(entry("type", "k"), base + 3, "the event type's text is not counted");
	assert_eq!(entry("t", "state key"), base + 8, "the state key's text is not counted");
	assert_eq!(live(3, 1).bytes, live(1, 1).bytes * 3, "an entry is not counted");
}

// Its ceiling takes one map of 10 KiB, not two.
fn walk() -> Result<(Walk<'static>, [OwnedEventId; 2])> {
	let mut walk = Walk::new(Inputs {
		room_id: room_id!("!walk:localhost"),
		room_version: &RoomVersionId::V11,
		create_event_id: event_id!("$create"),
		mode: WalkMode::Shadow,
		max_nodes: 8,
		top_prevs: PrevEvents::new(),
		attempt: None,
	})?;

	walk.max_live_bytes = 16 * 1024;

	Ok((walk, [event_id!("$a").to_owned(), event_id!("$b").to_owned()]))
}

// Each entry has a state key of its own, `len` bytes long.
fn live(entries: usize, len: usize) -> LiveState {
	let entries = 0..entries;
	let ids: StateIds = entries
		.map(|entry| format!("{entry:0len$}"))
		.map(|state_key| StateEventType::RoomMember.with_state_key(state_key.as_str()))
		.map(|key| (key, event_id!("$member").to_owned()))
		.collect();

	ids.into()
}
