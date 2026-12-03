#![cfg(test)]

use std::pin::pin;

use serde_json::{json, value::to_raw_value};
use tuwunel_core::{
	Err, Result, err,
	ruma::{
		CanonicalJsonObject, CanonicalJsonValue, EventId, MilliSecondsSinceUnixEpoch,
		OwnedEventId, RoomId, UInt, UserId,
		events::{StateEventType, room::message::RoomMessageEventContent},
	},
};
use tuwunel_matrix::{
	Event,
	pdu::{PduBuilder, into_outgoing_federation},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	sign::sign,
	timeline::timelined,
	wait::waiting,
};

mod client;
mod fixture;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/timeline.rs"]
mod timeline;

#[path = "fixture/wait.rs"]
mod wait;

const TOKEN: &str = "federation-prev-event-room-access-token";

/// An incoming event cannot name another room's event as a prev event.
///
/// The other room's event is already in our timeline, so it is not fetched
/// again; it is still checked for its room, as a fetched prev event is.
/// Otherwise the state before the incoming event would be the other room's.
/// The same holds when a stored prev event as old as the room's first event
/// names the other room's event. A backfilled event dated in the future must
/// not then make a later live event look old. A stored prev event is inserted
/// under its own claim, never under the incoming event's.
#[test]
fn prev_event_in_another_room_is_rejected() -> Result {
	boot("federation-prev-event-room", [], exercise)
}

// clippy before 1.94 counts awaited futures as stack
#[rustversion::attr(
	before(1.94),
	allow(clippy::allow_attributes, clippy::large_stack_frames)
)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "prevevents", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room_id = client.create_room(&json!({})).await?;
	let other_room_id = client.create_room(&json!({})).await?;
	let other_event_id = services
		.state_accessor
		.room_state_get_id(&other_room_id, &StateEventType::RoomMember, user_id.as_str())
		.await?;

	let local_event_id = services
		.state_accessor
		.room_state_get_id(&room_id, &StateEventType::RoomMember, user_id.as_str())
		.await?;

	let (event_id, pdu) =
		sign_message(services, &user_id, &room_id, &[&other_event_id], None).await?;

	assert_rejected(services, &room_id, &event_id, pdu, "single").await?;

	let (event_id, pdu) =
		sign_message(services, &user_id, &room_id, &[&local_event_id, &other_event_id], None)
			.await?;

	assert_rejected(services, &room_id, &event_id, pdu, "multiple").await?;

	let first_ts = services
		.timeline
		.first_pdu_in_room(&room_id)
		.await?
		.origin_server_ts();

	let prev_id =
		store_outlier(services, &user_id, &room_id, &other_event_id, Some(first_ts)).await?;

	let (event_id, pdu) = sign_message(services, &user_id, &room_id, &[&prev_id], None).await?;

	assert_rejected(services, &room_id, &event_id, pdu, "boundary").await?;
	assert!(
		!timelined(services, &prev_id).await?,
		"the stored prev event reached the timeline"
	);

	assert!(
		services
			.state
			.pdu_shortstatehash(&prev_id)
			.await
			.is_err(),
		"the rejected predecessor acquired a state association"
	);

	let (event_id, pdu) =
		sign_message(services, &user_id, &room_id, &[&local_event_id], None).await?;

	assert_accepted(services, &room_id, &event_id, pdu).await?;

	let (event_id, pdu) =
		sign_message(services, &user_id, &room_id, &[&local_event_id, &event_id], None).await?;

	assert_accepted(services, &room_id, &event_id, pdu).await?;

	let prev_id =
		store_outlier(services, &user_id, &room_id, &local_event_id, Some(first_ts)).await?;

	let (event_id, pdu) = sign_message(services, &user_id, &room_id, &[&prev_id], None).await?;

	assert_accepted(services, &room_id, &event_id, pdu).await?;
	assert!(
		timelined(services, &prev_id).await?,
		"the same-room predecessor did not reach the timeline"
	);

	assert!(
		services
			.state
			.pdu_shortstatehash(&prev_id)
			.await
			.is_ok(),
		"the same-room predecessor has no state association"
	);

	assert_prev_insert_claims_the_prev(services, &user_id, &room_id, &local_event_id).await?;
	assert_backdated_event_kept(services, &user_id, &room_id, &local_event_id).await?;
	assert_backfill_keeps_cutoff(services, &user_id, &room_id, &local_event_id).await
}

/// A stored prev event is inserted under its own claim alone.
///
/// The incoming event is claimed only at its own upgrade, after its prev
/// events are in the timeline, so a prev insert held at the insert lock holds
/// the prev's claim and leaves the incoming event's free.
async fn assert_prev_insert_claims_the_prev(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	prev_id: &EventId,
) -> Result {
	let outlier_id = store_outlier(services, user_id, room_id, prev_id, None).await?;
	let (event_id, pdu) = sign_message(services, user_id, room_id, &[&outlier_id], None).await?;
	let insert = services.timeline.mutex_insert.lock(room_id).await;
	let handled = services.event_handler.handle_incoming_pdu(
		services.globals.server_name(),
		room_id,
		&event_id,
		pdu,
		true,
	);

	let handled = pin!(handled);
	let handled = waiting(handled)
		.await
		.ok_or_else(|| err!("the prev event was inserted while the room was held"))?;

	let claimed = services.timeline.mutex_event.contains(&event_id);
	let prev_claimed = services
		.timeline
		.mutex_event
		.contains(&outlier_id);

	assert!(!claimed, "the incoming event was claimed before its own upgrade");
	assert!(prev_claimed, "the prev event was inserted without its claim");

	drop(insert);

	let accepted = handled.await?;

	assert!(accepted.is_some(), "the incoming event was not accepted");
	assert!(
		timelined(services, &outlier_id).await?,
		"the prev event did not reach the timeline"
	);

	assert!(
		timelined(services, &event_id).await?,
		"the incoming event did not reach the timeline"
	);

	Ok(())
}

/// An event extending our timeline is kept whatever date it claims.
///
/// An application service can date an event in the past without moving it from
/// the tip of the room. With its prev events missing, the same date marks an
/// event as older than the room.
async fn assert_backdated_event_kept(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	prev_id: &EventId,
) -> Result {
	let past_ts = MilliSecondsSinceUnixEpoch(UInt::new_saturating(1_000_000_000_000));
	let (event_id, pdu) =
		sign_message(services, user_id, room_id, &[prev_id], Some(past_ts)).await?;

	assert_accepted(services, room_id, &event_id, pdu).await?;

	let outlier_id = store_outlier(services, user_id, room_id, prev_id, None).await?;
	let (event_id, pdu) =
		sign_message(services, user_id, room_id, &[&outlier_id], Some(past_ts)).await?;

	let accepted = services
		.event_handler
		.handle_incoming_pdu(services.globals.server_name(), room_id, &event_id, pdu, true)
		.await?;

	assert!(accepted.is_none(), "the old gapped event was accepted");
	assert!(
		!timelined(services, &event_id).await?,
		"the old gapped event reached the timeline"
	);

	Ok(())
}

/// A backfilled event dated in the future does not make later live events
/// look old.
///
/// Backfilled events sort before the rest of the timeline, but the servers
/// that supplied them chose their timestamps.
async fn assert_backfill_keeps_cutoff(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	prev_id: &EventId,
) -> Result {
	let future_ts = MilliSecondsSinceUnixEpoch(UInt::new_saturating(8_000_000_000_000));
	let (backfill_id, backfill) =
		sign_message(services, user_id, room_id, &[prev_id], Some(future_ts)).await?;

	services
		.timeline
		.backfill_pdu(room_id, services.globals.server_name(), to_raw_value(&backfill)?)
		.await?;

	let first_id = services
		.timeline
		.first_pdu_in_room(room_id)
		.await?
		.event_id;

	assert_eq!(first_id, backfill_id, "the backfilled event is not the room's first");

	// Only an event with missing prev events is held against the cutoff.
	let outlier_id = store_outlier(services, user_id, room_id, prev_id, None).await?;
	let (event_id, pdu) = sign_message(services, user_id, room_id, &[&outlier_id], None).await?;

	assert_accepted(services, room_id, &event_id, pdu).await
}

async fn store_outlier(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	prev_id: &EventId,
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
) -> Result<OwnedEventId> {
	let (event_id, pdu) = sign_message(services, user_id, room_id, &[prev_id], timestamp).await?;

	services
		.event_handler
		.handle_incoming_pdu(services.globals.server_name(), room_id, &event_id, pdu, false)
		.await?;

	Ok(event_id)
}

async fn sign_message(
	services: &Services,
	user_id: &UserId,
	room_id: &RoomId,
	prev_event_ids: &[&EventId],
	timestamp: Option<MilliSecondsSinceUnixEpoch>,
) -> Result<(OwnedEventId, CanonicalJsonObject)> {
	let room_version = services.state.get_room_version(room_id).await?;
	let builder = PduBuilder {
		timestamp,
		..PduBuilder::timeline(&RoomMessageEventContent::text_plain("hello"))
	};

	let (_, mut pdu) = sign(services, user_id, room_id, builder).await?;

	let prev_events = prev_event_ids
		.iter()
		.map(|event_id| CanonicalJsonValue::String((*event_id).into()))
		.collect();

	pdu.insert("prev_events".into(), CanonicalJsonValue::Array(prev_events));

	let event_id = services
		.server_keys
		.gen_id_hash_and_sign_event(&mut pdu, &room_version)?;

	Ok((event_id, into_outgoing_federation(pdu, &room_version)))
}

async fn assert_rejected(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	pdu: CanonicalJsonObject,
	case: &str,
) -> Result {
	let state = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let result = services
		.event_handler
		.handle_incoming_pdu(services.globals.server_name(), room_id, event_id, pdu, true)
		.await;

	let Err(error) = result else {
		return Err!("{case}: an event with another room's prev event was accepted");
	};

	assert!(error.to_string().contains("wrong room"), "rejected for another reason: {error}");
	assert!(!timelined(services, event_id).await?, "the rejected event reached the timeline");

	assert!(
		services
			.state
			.pdu_shortstatehash(event_id)
			.await
			.is_err(),
		"the rejected event acquired a state association"
	);

	let current_state = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	assert_eq!(state, current_state);

	Ok(())
}

async fn assert_accepted(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	pdu: CanonicalJsonObject,
) -> Result {
	let result = services
		.event_handler
		.handle_incoming_pdu(services.globals.server_name(), room_id, event_id, pdu, true)
		.await?;

	assert!(result.is_some(), "same-room event was not accepted");
	assert!(
		timelined(services, event_id).await?,
		"the same-room event did not reach the timeline"
	);

	assert!(
		services
			.state
			.pdu_shortstatehash(event_id)
			.await
			.is_ok(),
		"the same-room event has no state association"
	);

	Ok(())
}
