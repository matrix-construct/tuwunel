//! Tests the memo of the state resolved for an event outside the timeline.

use ruma::{event_id, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, utils::u64_from_bytes};
use tuwunel_matrix::EventTypeExt;

use super::StateIds;
use crate::test_utils::{
	fixture, refused, room, store_unplaced_state, timeline_room, without_admin_room,
};

/// A memo's hit returns the handle its row names, with the state it holds.
///
/// The memoized state lacks the creator's join, so its handle is not the one
/// the room's pointer names. An event never memoized is a miss.
#[tokio::test]
async fn a_memo_hit_returns_the_handle_it_names() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let handler = &services.event_handler;
	let room_id = room_id!("!memoized:localhost");
	let events = room(services, room_id)?;
	let create_key = StateEventType::RoomCreate.with_state_key("");
	let state: StateIds = [(create_key, events[0].0.clone())].into();

	timeline_room(services, room_id, events).await?;

	let memoized = event_id!("$memoized:localhost");
	let missed = event_id!("$missed:localhost");

	handler
		.memoize_resolved_state(room_id, memoized, &state)
		.await;

	let row = services.db["eventid_resolvedstate"]
		.get(memoized)
		.await
		.expect("the memo is under the event it was given");

	let named = u64_from_bytes(&row)?;
	let hit = handler.cached_resolved_state(memoized).await?;
	let miss = handler.cached_resolved_state(missed).await?;
	let current = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	assert_eq!(hit, Some((named, state)), "the row's handle and the state it holds");
	assert_ne!(named, current, "a state other than the room's");
	assert_eq!(miss, None, "an event without a memo");

	Ok(())
}

/// A memo naming a state without a version is a miss, so the event's state is
/// resolved again.
///
/// A failed read of the version is an error instead: the memo may be good.
#[tokio::test]
async fn a_memo_naming_a_state_with_no_version_is_a_miss() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let handler = &services.event_handler;
	let memoized = event_id!("$memoized:localhost");
	let unplaced = store_unplaced_state(services, room_id!("!memoized:localhost")).await?;

	handler
		.stage_resolved_state(services.db.txn(), memoized, unplaced)
		.execute();

	let miss = handler.cached_resolved_state(memoized).await;

	assert!(matches!(miss, Ok(None)), "a memo of {unplaced}, without a version: {miss:?}");

	services.manifold.meta_read.fail();

	let failed = handler.cached_resolved_state(memoized).await;

	assert!(refused(&failed), "a failed read of the version answered {failed:?}");

	Ok(())
}
