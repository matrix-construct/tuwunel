//! A federated redaction takes back the notification of a local member its
//! replay rejoins.
//!
//! Bob's kick of Alice leaves her the notification his earlier message raised.
//! Her own message, branching from his and arriving after the kick, soft-fails,
//! and Bob's redaction of his message, following hers, adopts her branch. The
//! kick cites no membership of hers among its auth events, so resolution sorts
//! her join apart from the power events and applies it over the kick: the
//! redaction's write replays her join.

use ruma::{OwnedEventId, RoomId, RoomVersionId, UserId, room_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::event::Event;

use super::{MemberEvent, bob, member, member_event, opened, remote};
use crate::test_utils::{
	alice, fixture, readable, receive, remote_create, remote_key, remote_signed, signed,
	timeline_room,
};

const RECORDS: &str = "useridcount_notification";

/// A redaction whose replay rejoins a local member deletes the notification
/// record the member holds for the redacted event and takes back its count.
///
/// As indexed, Alice is out of the room until the replay stages, after the
/// refund reads its members. The redaction itself notifies no one under the
/// server's default rules, so her count falls to zero.
#[tokio::test]
async fn a_replayed_join_is_refunded_the_redacted_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, origin) = (room_id!("!refunded:remote.example"), remote());
	let key = remote_key(services, origin)?;
	let sign = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);

	services
		.users
		.create(alice(), Some("password"), None)
		.await?;

	let create = sign(remote_create(room, bob()))?;
	let create_id = &create.0;
	let [creator_join, public] = opened(&sign, room, create_id)?;
	let creator_auth = [create_id, &creator_join.0];
	let joined = member(room, alice(), &public.0, &[create_id, &public.0], (4, 4));
	let joined = signed(services, &RoomVersionId::V11, joined)?;
	let joined_id = joined.0.clone();
	let target = sign(message(room, bob(), &joined_id, &creator_auth, (5, 5)))?;
	let target_id = target.0.clone();
	let kick = member_event(MemberEvent {
		room,
		sender: bob(),
		target: alice(),
		membership: "leave",
		prev: &target_id,
		auth: &creator_auth,
		depth: 6,
		ts: 6,
	});

	let kick = sign(kick)?;
	let branch = message(room, alice(), &target_id, &[create_id, &joined_id], (6, 7));
	let branch = signed(services, &RoomVersionId::V11, branch)?;
	let branch_id = branch.0.clone();
	let redaction = sign(redaction(room, &target_id, &branch_id, &creator_auth, (7, 30)))?;

	timeline_room(services, room, [create, creator_join, public, joined]).await?;
	receive(services, origin, room, target).await?;

	let count = services
		.timeline
		.get_pdu_count(&target_id)
		.await?
		.into_unsigned();

	let record = || readable(services, RECORDS, (alice(), count));
	let notification_count = || services.pusher.notification_count(alice(), room);
	let in_room = || services.state_cache.is_joined(alice(), room);

	assert!(record(), "Bob's message notifies Alice");
	assert_eq!(notification_count().await, 1);

	receive(services, origin, room, kick).await?;
	receive(services, origin, room, branch).await?;

	let kicked = !in_room().await;
	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&branch_id)
		.await?;

	assert!(kicked, "the kick takes Alice out");
	assert!(record(), "and leaves her the record");
	assert_eq!(notification_count().await, 1, "and the count");
	assert!(soft_failed, "her branch's message is soft-failed");

	receive(services, origin, room, redaction).await?;

	let redacted = services
		.timeline
		.get_pdu(&target_id)
		.await?
		.is_redacted();

	assert!(redacted, "Bob's redaction applies");
	assert!(in_room().await, "and its replay rejoins Alice");
	assert!(!record(), "the refund deletes her record");
	assert_eq!(notification_count().await, 0, "and takes back her count");

	Ok(())
}

fn message(
	room: &RoomId,
	sender: &UserId,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
	(depth, ts): (u64, u64),
) -> JsonValue {
	json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": "hello" },
		"room_id": room,
		"sender": sender,
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}

fn redaction(
	room: &RoomId,
	redacts: &OwnedEventId,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
	(depth, ts): (u64, u64),
) -> JsonValue {
	json!({
		"type": "m.room.redaction",
		"content": { "redacts": redacts },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}
