//! A replayed departure of a local user stages the user's badge with the event
//! that replays it, and push leaves the user out.
//!
//! Dave's ban of Alice soft-fails once the room's power levels take his power
//! away. Bob's later change of the power levels, following the ban, gives it
//! back and wins resolution, so the change's write replays the ban.

use ruma::{OwnedEventId, RoomId, RoomVersionId, events::room::member::MembershipState, room_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment};

use super::{MemberEvent, bob, dave, member, member_event, opened, remote};
use crate::test_utils::{
	alice, badges, fixture, http_pusher, put_member_count_rule, receive, remote_create,
	remote_key, remote_signed, signed, timeline_room,
};

const PUSHKEY: &str = "alice-http";

/// A replayed ban of a local user queues exactly one badge for the user and
/// does not push the user the event.
///
/// Alice's rule for a room of two joined members, Bob and Dave once she is
/// banned, would notify her were she still among the recipients.
#[tokio::test]
async fn a_replayed_ban_stages_the_members_badge() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, origin) = (room_id!("!banned:remote.example"), remote());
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
	let empowered = json!({ bob().as_str(): 100, dave().as_str(): 50 });
	let levels = sign(power_levels(room, &empowered, &public.0, &creator_auth, (4, 4)))?;
	let join_auth = [create_id, &levels.0, &public.0];
	let joined = member(room, alice(), &levels.0, &join_auth, (5, 5));
	let joined = signed(services, &RoomVersionId::V11, joined)?;
	let moderator = sign(member(room, dave(), &joined.0, &join_auth, (6, 6)))?;
	let level_auth = [create_id, &creator_join.0, &levels.0];
	let demoted = json!({ bob().as_str(): 100 });
	let demotion = sign(power_levels(room, &demoted, &moderator.0, &level_auth, (7, 10)))?;
	let ban_auth = [create_id, &levels.0, &moderator.0, &joined.0];
	let ban = member_event(MemberEvent {
		room,
		sender: dave(),
		target: alice(),
		membership: "ban",
		prev: &moderator.0,
		auth: &ban_auth,
		depth: 7,
		ts: 11,
	});

	let ban = sign(ban)?;
	let ban_id = ban.0.clone();
	let restoration = sign(power_levels(room, &empowered, &ban_id, &level_auth, (8, 30)))?;

	timeline_room(services, room, [
		create,
		creator_join,
		public,
		levels,
		joined,
		moderator,
		demotion,
	])
	.await?;

	receive(services, origin, room, ban).await?;

	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&ban_id)
		.await?;

	assert!(soft_failed, "the ban is soft-failed against the demotion");

	http_pusher(services, alice(), PUSHKEY);
	put_member_count_rule(services, alice(), 2, &json!(["notify"])).await?;
	receive(services, origin, room, restoration).await?;

	let membership = services
		.state_accessor
		.get_member(room, alice())
		.await?
		.membership;

	let joined = services
		.state_cache
		.is_joined(alice(), room)
		.await;

	let notified = services
		.pusher
		.notification_count(alice(), room)
		.await;

	assert_eq!(membership, MembershipState::Ban, "the room's state bans Alice");
	assert!(!joined, "and the replay takes her rows out");
	assert_eq!(badges(services, alice(), PUSHKEY).await, 1, "her one badge");
	assert_eq!(notified, 0, "and push leaves her out");

	Ok(())
}

fn power_levels(
	room: &RoomId,
	users: &JsonValue,
	prev: &OwnedEventId,
	auth: &[&OwnedEventId],
	(depth, ts): (u64, u64),
) -> JsonValue {
	json!({
		"type": "m.room.power_levels",
		"state_key": "",
		"content": {
			"users": users,
			"users_default": 0,
			"events_default": 0,
			"state_default": 50,
			"ban": 50,
			"kick": 50,
			"redact": 50,
			"invite": 0,
		},
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": ts,
		"depth": depth,
		"prev_events": [prev],
		"auth_events": auth,
	})
}
