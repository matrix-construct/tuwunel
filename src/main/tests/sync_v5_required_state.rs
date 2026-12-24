#![cfg(test)]

use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{OwnedRoomId, OwnedUserId, RoomId, events::StateEventType},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	required_state::expect_state,
};

mod client;
mod fixture;
mod sliding_sync;

#[path = "client/put.rs"]
mod put;

#[path = "sliding_sync/required_state.rs"]
mod required_state;

#[path = "sliding_sync/resume.rs"]
mod resume;

#[path = "client/state.rs"]
mod state;

const TOKEN: &str = "sync-v5-required-state-test-access-token";
const BEACON: &str = "org.matrix.msc3672.beacon_info";
const PINNED: &str = "m.room.pinned_events";
const MEMBER: &str = "m.room.member";
const LOGGING_OFF: [&str; 1] = ["logging.enable=false"];

#[test]
#[tracing::instrument(level = "debug", skip_all)]
fn configuration_changes_only_deliver_newly_required_state() -> Result {
	boot("sync-v5-required-state", LOGGING_OFF, exercise)
}

/// A member event reached by a selector and lazy-loaded from the timeline is
/// sent once, on a room's first delivery and on a later one.
///
/// State of another type under the member's own ID is still sent, as is the
/// member when the timeline is empty.
#[test]
#[tracing::instrument(level = "debug", skip_all)]
fn a_member_two_selectors_reach_is_sent_once() -> Result {
	boot("sync-v5-required-member", LOGGING_OFF, exercise_member)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let client = Client { services, base, token: TOKEN };
	let (user, room) = user_in_room(&client, "requiredstate").await?;

	let beacon_id = client
		.put_state(&room, BEACON, user.as_str(), &json!({ "live": true }))
		.await?;

	let pinned_id = client
		.put_state(&room, PINNED, "", &json!({ "pinned": [] }))
		.await?;

	let listed = config(&room, 1, "*", false);
	let opened = config(&room, 20, "*", true);
	let initial = client.sync(None, &listed).await?;

	expect_state(&initial, &room, &[beacon_id.as_str()], "initial")?;

	let location_path = format!("rooms/{room}/send/org.matrix.msc3672.beacon/location");
	let location = json!({
		"m.relates_to": { "rel_type": "m.reference", "event_id": beacon_id },
		"org.matrix.msc3488.location": { "uri": "geo:0,0" },
	});

	client.put(&location_path, &location).await?;

	let ordinary = client.sync(Some(&initial), &listed).await?;

	expect_state(&ordinary, &room, &[], "location update")?;

	let raised = client
		.sync(Some(&ordinary), &config(&room, 20, "*", false))
		.await?;

	expect_state(&raised, &room, &[], "increased timeline limit")?;

	let lowered = client.sync(Some(&raised), &listed).await?;

	expect_state(&lowered, &room, &[], "decreased timeline limit")?;

	let subscribed = client.sync(Some(&lowered), &opened).await?;

	expect_state(&subscribed, &room, &[pinned_id.as_str()], "added subscription")?;

	let narrowed = client.sync(Some(&subscribed), &listed).await?;

	expect_state(&narrowed, &room, &[], "removed subscription")?;

	let pinned_id = client
		.put_state(&room, PINNED, "", &json!({ "pinned": [beacon_id] }))
		.await?;

	let consumed = client.sync(Some(&narrowed), &listed).await?;

	expect_state(&consumed, &room, &[], "unrequested pinned update")?;

	let reopened = client.sync(Some(&consumed), &opened).await?;

	expect_state(&reopened, &room, &[pinned_id.as_str()], "restored subscription")?;

	let replayed = client.sync(Some(&consumed), &opened).await?;

	expect_state(&replayed, &room, &[pinned_id.as_str()], "lost response replay")?;

	let stopped_id = client
		.put_state(&room, BEACON, user.as_str(), &json!({ "live": false }))
		.await?;

	let changed = client.sync(Some(&replayed), &opened).await?;

	expect_state(&changed, &room, &[stopped_id.as_str()], "changed beacon")?;

	let selected = config(&room, 20, user.as_str(), true);
	let exact = client.sync(Some(&changed), &selected).await?;

	expect_state(&exact, &room, &[], "wildcard narrowed to exact key")?;

	let other_id = client
		.put_state(&room, BEACON, "other", &json!({ "live": true }))
		.await?;

	let consumed = client.sync(Some(&exact), &selected).await?;

	expect_state(&consumed, &room, &[], "unrequested beacon key")?;

	let wildcard = client.sync(Some(&consumed), &opened).await?;

	expect_state(&wildcard, &room, &[other_id.as_str()], "exact key widened to wildcard")
}

/// Registers a user under the client's token and creates their public room.
///
/// The user is its only member.
async fn user_in_room(
	client: &Client<'_>,
	localpart: &str,
) -> Result<(OwnedUserId, OwnedRoomId)> {
	let user = register(client.services, localpart, client.token).await?;
	let room = client
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	Ok((user, room))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise_member(services: &Services, base: &str) -> Result {
	let client = Client { services, base, token: TOKEN };
	let (user, room) = user_in_room(&client, "requiredmember").await?;
	let user = user.as_str();
	let beacon_id = client
		.put_state(&room, BEACON, user, &json!({ "live": true }))
		.await?;

	let join_id = services
		.state_accessor
		.room_state_get_id(&room, &StateEventType::RoomMember, user)
		.await?;

	let expected = [join_id.as_str(), beacon_id.as_str()];
	let own = member_config("own", "$ME", 20);
	let opens_with = async |config: &Value, context| {
		let opened = client.sync(None, config).await?;

		expect_state(&opened, &room, &expected, context).map(|()| opened)
	};

	let opened = opens_with(&own, "own member beside lazy members").await?;

	opens_with(&member_config("listed", "*", 20), "every member beside lazy members").await?;
	opens_with(&member_config("empty", "$ME", 0), "own member with an empty timeline").await?;

	let renamed = json!({ "membership": "join", "displayname": "renamed" });
	let renamed_id = client
		.put_state(&room, MEMBER, user, &renamed)
		.await?;

	let resumed = client.sync(Some(&opened), &own).await?;

	expect_state(&resumed, &room, &[renamed_id.as_str()], "changed own member")
}

fn member_config(conn_id: &str, key: &str, limit: u64) -> Value {
	json!({
		"conn_id": conn_id,
		"lists": { "all": {
			"ranges": [[0, 9]],
			"required_state": [[MEMBER, key], [MEMBER, "$LAZY"], [BEACON, "*"]],
			"timeline_limit": limit,
		} },
	})
}

fn config(room: &RoomId, limit: u64, key: &str, subscribed: bool) -> Value {
	let subscriptions = match subscribed {
		| false => json!({}),
		| true =>
			json!({ room.as_str(): { "required_state": [[PINNED, ""]], "timeline_limit": 20 } }),
	};

	json!({
		"conn_id": "required-state",
		"lists": { "all": {
			"ranges": [[0, 9]], "required_state": [[BEACON, key]], "timeline_limit": limit,
		} },
		"room_subscriptions": subscriptions,
	})
}
