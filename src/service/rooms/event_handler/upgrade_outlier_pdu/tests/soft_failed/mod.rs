//! An event received again over an unreadable soft-fail marker, or over an
//! unreadable timeline mapping under its guard, is refused with the read's
//! error.
//!
//! The fork these tests build withholds a sticky message the room's state alone
//! refused, so the room keeps its marker and its candidate.

use std::collections::BTreeSet;

use ruma::{OwnedEventId, RoomId, RoomVersionId, room_id};
use serde_json::json;
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{result::NotFound, time::now_millis},
};

use super::{RemoteRoom, SignedEvent, bob, candidate_key, remote, remote_room};
use crate::{
	Services,
	test_utils::{failed_read, fixture, leaves, receive, remote_signed},
};

/// A remote room whose creator left on one branch while a message of theirs
/// stayed on the other.
///
/// The message and the leave both follow the creator's join, so the room's
/// leaves are the two, and resolution leaves the creator out of its state.
struct Fork {
	/// The creator's message after their join, accepted.
	message: SignedEvent,

	/// The creator's leave after their join, accepted on its own branch.
	leave: OwnedEventId,

	/// The creator's sticky message after `message`, signed and not received.
	sticky: SignedEvent,
}

/// A withheld event received again over a soft-fail marker that cannot be read
/// is refused with the read's error, keeping its marker and its candidate.
///
/// Read as unmarked, the event would be weighed again past its backoff.
#[tokio::test]
async fn a_soft_failed_event_over_an_unreadable_marker_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!marker:remote.example");
	let Fork { leave, sticky, .. } = fork(services, room).await?;
	let sticky_id = sticky.0.clone();

	withhold(services, room, sticky.clone()).await?;
	services.event_handler.standing_marker.fail();

	let error = receive(services, remote(), room, sticky)
		.await
		.expect_err("the marker read must refuse it");

	let marked = services
		.pdu_metadata
		.is_event_soft_failed(&sticky_id)
		.await?;

	let candidate = candidate_key(services, room, &sticky_id).await?;
	let withheld = services.db["roomid_softfailedsticky"].get_blocking(&candidate);
	let appended = services.timeline.get_pdu_id(&sticky_id).await;
	let outlier = services
		.timeline
		.get_outlier_pdu(&sticky_id)
		.await;

	assert_eq!(error.to_string(), failed_read().to_string(), "the marker's read error");
	assert!(marked, "the marker stays");
	assert!(withheld.is_ok(), "with its candidate");
	assert!(appended.is_missing(), "and the event off the timeline");
	assert!(outlier.is_ok(), "an outlier");
	assert_eq!(leaves(services, room).await, [leave], "the frontier is unchanged");

	Ok(())
}

/// An accepted event received again over a timeline mapping that cannot be read
/// is refused with the read's error, unchanged.
///
/// Its fast check reads the failure as absent, leaving the decisive read under
/// its guard to refuse it. Read as a miss there, the event would be weighed
/// again, fail against the room's state and gain a marker beside its row.
#[tokio::test]
async fn an_accepted_event_over_an_unreadable_mapping_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!mapping:remote.example");
	let Fork { message, sticky, .. } = fork(services, room).await?;
	let message_id = message.0.clone();

	withhold(services, room, sticky).await?;

	let pdu_id = services.timeline.get_pdu_id(&message_id).await?;
	let before = leaves(services, room).await;

	services.event_handler.accepted_mapping.fail();
	services.timeline.event_mapping.fail();

	let error = receive(services, remote(), room, message)
		.await
		.expect_err("the mapping read must refuse it");

	let mapped = services.timeline.get_pdu_id(&message_id).await?;
	let marked = services
		.pdu_metadata
		.is_event_soft_failed(&message_id)
		.await?;

	assert_eq!(error.to_string(), failed_read().to_string(), "the mapping's read error");
	assert_eq!(mapped, pdu_id, "the message keeps its row");
	assert!(!marked, "and gains no marker");
	assert_eq!(leaves(services, room).await, before, "the frontier is unchanged");

	Ok(())
}

/// Accepts the creator's message and leave in `room` on separate branches, and
/// signs a sticky child of the message.
///
/// The sticky message passes against the message's state and fails against the
/// room's alone.
async fn fork(services: &Services, room: &RoomId) -> Result<Fork> {
	let RemoteRoom { key, create_id, join } = remote_room(services, room).await?;
	let sign = |event| remote_signed(remote(), &key, &RoomVersionId::V11, event);
	let join_id = join.0.clone();
	let creator = bob();
	let message = sign(json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "before" },
		"room_id": room,
		"sender": creator,
		"origin_server_ts": 2,
		"depth": 3,
		"prev_events": [join_id],
		"auth_events": [create_id, join_id],
	}))?;

	let leave = sign(json!({
		"type": "m.room.member",
		"state_key": creator,
		"content": { "membership": "leave" },
		"room_id": room,
		"sender": creator,
		"origin_server_ts": 3,
		"depth": 3,
		"prev_events": [join_id],
		"auth_events": [create_id, join_id],
	}))?;

	let sticky = sign(json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "after" },
		"msc4354_sticky": { "duration_ms": 600_000 },
		"room_id": room,
		"sender": creator,
		"origin_server_ts": now_millis(),
		"depth": 4,
		"prev_events": [message.0],
		"auth_events": [create_id, join_id],
	}))?;

	let leave_id = leave.0.clone();

	// In order: the message and the leave cite the join.
	for event in [join, message.clone(), leave] {
		let placed = receive(services, remote(), room, event).await?;

		assert!(placed.is_some(), "the fork's events are accepted");
	}

	let frontier: BTreeSet<_> = leaves(services, room).await.into_iter().collect();
	let joined = services
		.state_cache
		.is_joined(creator, room)
		.await;

	assert_eq!(
		frontier,
		[message.0.clone(), leave_id.clone()].into(),
		"both branches are leaves"
	);
	assert!(!joined, "and the room's state leaves the creator out");

	Ok(Fork { message, leave: leave_id, sticky })
}

/// Receives the fork's sticky message, which the room withholds with a
/// candidate.
///
/// Withholding it takes the message it cites off the frontier, leaving the
/// leave.
async fn withhold(services: &Services, room: &RoomId, sticky: SignedEvent) -> Result {
	let sticky_id = sticky.0.clone();
	let handled = receive(services, remote(), room, sticky).await?;
	let marked = services
		.pdu_metadata
		.is_event_soft_failed(&sticky_id)
		.await?;

	let candidate = candidate_key(services, room, &sticky_id).await?;
	let withheld = services.db["roomid_softfailedsticky"].get_blocking(&candidate);

	assert!(handled.is_none(), "the sticky message is not placed");
	assert!(marked, "it is soft-failed");
	assert!(withheld.is_ok(), "and withheld");

	Ok(())
}
