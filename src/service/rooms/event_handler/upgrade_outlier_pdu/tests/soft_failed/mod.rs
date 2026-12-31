//! A soft-failed event's verdict commits in one write.
//!
//! A room deleted meanwhile, an unreadable frontier, an unreadable soft-fail
//! marker when the event is received again, or an unreadable timeline mapping
//! under its guard refuses the event with the read's error.
//!
//! The fork most of these tests build withholds a sticky message the room's
//! state alone refused, so the room keeps its marker and its candidate.

use std::collections::BTreeSet;

use ruma::{OwnedEventId, RoomId, RoomVersionId, event_id, room_id};
use serde_json::{from_value, json};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{result::NotFound, time::now_millis},
};
use tuwunel_database::{keyval::KeyBuf, serialize_key};
use tuwunel_matrix::{Event, PduEvent};

use super::{
	super::soft_fail::Verdict, RemoteRoom, SignedEvent, bob, candidate_key, remote, remote_room,
};
use crate::{
	Services,
	rooms::manifold::Before,
	test_utils::{
		failed_read, fixture, leaves, one_write, pdu_json, readable, receive, remote_signed,
		with_field,
	},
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

/// The fork's sticky message commits, in one write, its association with the
/// state before it, the reference to the message it cites, the room's frontier
/// without that message, its marker and its candidate.
///
/// Every probe checks all of them at its row's first notification, so any of
/// them committed in a write of its own fails a probe.
#[tokio::test]
async fn commits_its_verdict_in_one_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!verdict:remote.example");
	let Fork { message, leave, sticky } = fork(services, room).await?;
	let (message_id, sticky_id) = (message.0, sticky.0.clone());
	let shorteventid = services
		.short
		.get_or_create_shorteventid(&sticky_id)
		.await?;

	let association = KeyBuf::from_slice(&shorteventid.to_be_bytes());
	let reference = serialize_key((room, &*message_id))?;
	let candidate = candidate_key(services, room, &sticky_id).await?;
	let rows = [
		("shorteventid_shortstatehash", association.clone()),
		("softfailedeventids", KeyBuf::from_slice(sticky_id.as_bytes())),
		("referencedevents", reference.clone()),
		("roomid_pduleaves", serialize_key((room, &*leave))?),
		("roomid_softfailedsticky", candidate.clone()),
	];

	let received = async {
		let placed = receive(services, remote(), room, sticky).await?;

		assert!(placed.is_none(), "the sticky message is not placed");

		Ok(())
	};

	let seen = one_write(services, &rows, received, move |services| {
		let present = |map: &str, key: &[u8]| services.db[map].get_blocking(key).is_ok();

		present("shorteventid_shortstatehash", &association)
			&& present("softfailedeventids", sticky_id.as_bytes())
			&& present("referencedevents", &reference)
			&& present("roomid_softfailedsticky", &candidate)
			&& !readable(services, "roomid_pduleaves", (room, &*message_id))
	})
	.await?;

	assert_eq!(seen, [Some(true); 5], "a row of the verdict outside its write");
	assert_eq!(leaves(services, room).await, [leave], "the leave stays the frontier");

	Ok(())
}

/// A soft-failed event citing every leaf keeps the room's frontier rather than
/// empty it, and is still marked.
///
/// No forward extremity remains beside it, and an empty remainder tells the
/// verdict's write to keep the stored ones, so the join it cites stays.
#[tokio::test]
async fn citing_every_leaf_keeps_the_frontier() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!cited:remote.example");
	let RemoteRoom { join, .. } = remote_room(services, room).await?;
	let join_id = join.0.clone();

	receive(services, remote(), room, join).await?;

	let event_id = event_id!("$cites:remote.example");
	let event = pdu_json(event_id, room, bob(), "m.room.message", &json!({ "body": "cites" }));
	let pdu: PduEvent = from_value(with_field(event, "prev_events", json!([join_id])))?;
	let verdict = bare_verdict(services, &pdu).await?;
	let state_lock = services.state.mutex.lock(room).await;

	services
		.event_handler
		.record_soft_failed(verdict, &state_lock)
		.await?;

	drop(state_lock);

	let marked = services
		.pdu_metadata
		.is_event_soft_failed(event_id)
		.await?;

	assert_eq!(leaves(services, room).await, [join_id], "the frontier stays");
	assert!(marked, "and the event is marked");

	Ok(())
}

/// The verdict of an event soft-failed over the room's current state.
///
/// It leaves the stored frontier alone, withholds nothing and waits for no event.
async fn bare_verdict<'a>(services: &Services, pdu: &'a PduEvent) -> Result<Verdict<'a>> {
	let shorteventid = services
		.short
		.get_or_create_shorteventid(pdu.event_id())
		.await?;

	let shortstatehash = services
		.state
		.get_room_shortstatehash(pdu.room_id())
		.await?;

	Ok(Verdict {
		pdu,
		before: (shorteventid, Before::Committed(shortstatehash)),
		leafs: &[],
		withhold: false,
		awaits: None,
	})
}

/// A soft-failed event whose room was deleted while it waited for the room's
/// state lock is refused, with nothing of its verdict written.
///
/// A deletion sweeps the room's markers and deletes its short ID last, all
/// under that lock, so a marker written after it would outlive the room. The
/// test stands in for that aftermath: holding the lock, it deletes the short
/// ID alone, then writes the verdict directly.
#[tokio::test]
async fn a_deleted_room_refuses_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!deleted:remote.example");
	let RemoteRoom { join, .. } = remote_room(services, room).await?;
	let join_id = join.0.clone();

	receive(services, remote(), room, join).await?;

	let event_id = event_id!("$orphan:remote.example");
	let event = pdu_json(event_id, room, bob(), "m.room.message", &json!({ "body": "orphan" }));
	let pdu: PduEvent = from_value(with_field(event, "prev_events", json!([join_id])))?;
	let verdict = bare_verdict(services, &pdu).await?;
	let state_lock = services.state.mutex.lock(room).await;

	services.short.delete_shortroomid(room).await?;

	let refused = services
		.event_handler
		.record_soft_failed(verdict, &state_lock)
		.await;

	drop(state_lock);

	let marked = services
		.pdu_metadata
		.is_event_soft_failed(event_id)
		.await?;

	let association = services.state.pdu_shortstatehash(event_id).await;

	assert!(refused.is_missing(), "the room's missing short ID refuses it");
	assert!(!marked, "with no marker");
	assert!(association.is_missing(), "and no state recorded");

	Ok(())
}

/// The fork's sticky message over a frontier that cannot be read is refused
/// with the read's error, with nothing of its verdict written.
///
/// Its frontier replaces the stored one, so a replacement past the failed read
/// would leave rows it never read beside the new ones. The message stays an
/// unmarked outlier.
#[tokio::test]
async fn an_unreadable_frontier_refuses_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!band:remote.example");
	let Fork { message, leave, sticky } = fork(services, room).await?;
	let (message_id, sticky_id) = (message.0, sticky.0.clone());

	services.state.leaf_scan.fail();

	let error = receive(services, remote(), room, sticky)
		.await
		.expect_err("the frontier read must refuse it");

	let marked = services
		.pdu_metadata
		.is_event_soft_failed(&sticky_id)
		.await?;

	let association = services
		.state
		.pdu_shortstatehash(&sticky_id)
		.await;

	let referenced = services
		.pdu_metadata
		.is_event_referenced(room, &message_id)
		.await?;

	let candidate = candidate_key(services, room, &sticky_id).await?;
	let withheld = services.db["roomid_softfailedsticky"].get_blocking(&candidate);
	let outlier = services
		.timeline
		.get_outlier_pdu(&sticky_id)
		.await;

	let frontier: BTreeSet<_> = leaves(services, room).await.into_iter().collect();

	assert_eq!(error.to_string(), failed_read().to_string(), "the frontier's read error");
	assert!(!marked, "no marker");
	assert!(association.is_missing(), "no state recorded");
	assert!(!referenced, "no reference to the message");
	assert!(withheld.is_missing(), "no candidate");
	assert!(outlier.is_ok(), "and the message stays an outlier");
	assert_eq!(frontier, [message_id, leave].into(), "the frontier is unchanged");

	Ok(())
}

/// A withheld event received again over a soft-fail marker that cannot be read
/// is refused with the read's error, keeping its marker and its candidate.
///
/// Read as unmarked, the event would be weighed again past its backoff.
#[tokio::test]
async fn an_unreadable_marker_refuses_the_event() -> Result {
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
