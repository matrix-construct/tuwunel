//! The states before a room's events, and events that branch from an earlier one.
//!
//! No fixture here moves the room's current state back. A state is damaged in the
//! event's own record, and a sibling arrives as a peer's event does.

use std::iter::once;

use futures::TryFutureExt;
use tuwunel_core::{
	Result, boxed, err,
	ruma::{EventId, OwnedEventId, RoomId, UserId},
};
use tuwunel_matrix::{TypeStateKey, pdu::PduBuilder};
use tuwunel_service::{Services, rooms::short::ShortStateHash};

use super::helpers::{assert_accepts, forward_extremities};

/// A state handle no store holds.
///
/// It is far above any count a test reaches, so no writer draws it.
const DANGLING: ShortStateHash = 1 << 42;

/// Points an event's state record at a state no store holds.
///
/// Reading the event's state then fails, and the room's current state still
/// reads in full.
pub(super) async fn dangle_state(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
) -> Result {
	let state = &services.state;
	let accessor = &services.state_accessor;
	let current = state.get_room_shortstatehash(room_id).await?;

	record_state_before(services, event_id, DANGLING).await?;
	services.clear_cache().await;

	let recorded = state.pdu_shortstatehash(event_id).await?;
	let dangling = accessor.state_full_keyed_complete(DANGLING).await;
	let pointer = state.get_room_shortstatehash(room_id).await?;

	assert_eq!(recorded, DANGLING, "{event_id} records another state");
	assert!(dangling.is_err(), "a store holds the dangling state");
	assert_eq!(pointer, current, "the damage moved the current state of {room_id}");

	accessor
		.state_full_keyed_complete(current)
		.map_ok(drop)
		.map_err(|error| err!("dangling {event_id} left {room_id} unreadable: {error}"))
		.await
}

pub(super) async fn record_state_before(
	services: &Services,
	event_id: &EventId,
	shortstatehash: ShortStateHash,
) -> Result {
	let shorteventid = services.short.get_shorteventid(event_id).await?;

	services
		.db
		.get("shorteventid_shortstatehash")?
		.insert(&shorteventid.to_be_bytes(), shortstatehash.to_be_bytes());

	Ok(())
}

pub(super) async fn state_before(
	services: &Services,
	event_id: &EventId,
) -> Result<Vec<(TypeStateKey, OwnedEventId)>> {
	let shortstatehash = services
		.state
		.pdu_shortstatehash(event_id)
		.await?;

	services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.await
}

/// Delivers an event over `prev` alone, beside the room's newer events.
///
/// The event joins the leaves the room already had.
// size firewall
#[boxed]
pub(super) async fn deliver_sibling<'a>(
	services: &'a Services,
	builder: PduBuilder,
	sender: &'a UserId,
	room_id: &'a RoomId,
	prev: &'a EventId,
) -> Result<OwnedEventId> {
	let state_lock = services.state.mutex.lock(room_id).await;
	let leaves = forward_extremities(services, room_id).await;

	// An event is built over the room's leaves, so `prev` is the only one meanwhile.
	services
		.state
		.set_forward_extremities(room_id, once(prev), &state_lock)
		.await?;

	let signed = services
		.timeline
		.create_hash_and_sign_event(builder, sender, room_id, &state_lock)
		.await;

	services
		.state
		.set_forward_extremities(room_id, leaves.iter().map(AsRef::as_ref), &state_lock)
		.await?;

	drop(state_lock);

	let (pdu, pdu_json) = signed?;

	assert!(pdu.prev_events.iter().eq([prev]), "a sibling follows {prev} alone");
	assert_accepts(services, room_id, &pdu, pdu_json, "sibling").await?;

	Ok(pdu.event_id)
}
