#![cfg(test)]

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, err,
	ruma::{CanonicalJsonObject, CanonicalJsonValue, RoomId, events::StateEventType},
	utils::BoolExt,
};
use tuwunel_matrix::Event;
use tuwunel_service::{Services, rooms::timeline::Collision};

use self::{
	client::{Client, field, register},
	fixture::boot,
	refused::refused,
};

#[path = "client/answered.rs"]
mod answered;
mod client;
mod fixture;
#[path = "client/get.rs"]
mod get;
#[path = "client/refused.rs"]
mod refused;

const TOKEN: &str = "create-room-fixed-timestamp-test-access-token";

// A past timestamp no server-chosen create event carries.
const TIMESTAMP: u64 = 1_700_000_000_000;

// The year 3000, past any allowance for clock skew.
const FUTURE: u64 = 32_503_680_000_000;

/// Drives createRoom with a client-chosen create timestamp and expected ID.
///
/// The timestamp is stored on the create event, and one ahead of the clock is
/// refused. A second create with the same inputs hashes to the same room, so
/// it is refused and the first room is left alone; an expected ID the hash
/// disagrees with is refused before anything is stored. A server-owned create
/// that lands on a taken ID is rehashed with a nonce instead.
#[test]
fn a_fixed_create_timestamp_is_honoured_and_never_reused() -> Result {
	boot("create-room-fixed-timestamp", ["logging.enable=false"], exercise)
}

/// A room whose own rules refuse its initial state answers
/// `M_INVALID_ROOM_STATE`.
///
/// The first is the specification's example: the creator's level is below the
/// one the request sets for the room's name.
///
/// Other mistakes keep their own codes: `M_INVALID_PARAM` for power levels that
/// cannot be read, `M_BAD_JSON` for an event without a type or a server ACL that
/// denies this server, and `M_TOO_LARGE` for an oversized topic. A room with
/// nothing to refuse is made.
#[test]
fn an_initial_state_the_room_refuses_is_invalid() -> Result {
	boot("create-room-invalid-state", ["logging.enable=false"], invalid_state)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn invalid_state(services: &Services, base: &str) -> Result {
	register(services, "invalidstate", TOKEN).await?;

	let client = Client { services, base, token: TOKEN };
	let url = client.url("createRoom");
	let create = async |body: Value| {
		client
			.post_url(&url, &with_version(body, "11"))
			.await
	};
	let above = |event_type: &str| json!({ "events": { event_type: 101 } });
	let topic_type = "m.room.topic";
	let topic = json!([{ "type": topic_type, "content": { "topic": "t" } }]);
	let bodies = [
		json!({ "name": "n", "power_level_content_override": above("m.room.name") }),
		json!({ "topic": "t", "power_level_content_override": above(topic_type) }),
		json!({ "initial_state": topic, "power_level_content_override": above(topic_type) }),
		json!({ "power_level_content_override": above("m.room.join_rules") }),
		json!({
			"room_alias_name": "refused",
			"power_level_content_override": above("m.room.canonical_alias"),
		}),
	];

	for body in bodies {
		refused(create(body).await?, StatusCode::BAD_REQUEST, "M_INVALID_ROOM_STATE").await?;
	}

	let malformed = json!({ "power_level_content_override": { "events": 5 } });

	refused(create(malformed).await?, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

	let untyped = json!({ "initial_state": [{ "content": {} }] });

	refused(create(untyped).await?, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

	let oversized = json!({ "topic": "t".repeat(70_000) });

	refused(create(oversized).await?, StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE").await?;

	refuses_a_denying_acl(&client).await?;

	let accepted = create(json!({ "name": "n", "topic": "t" })).await?;

	assert_eq!(accepted.status(), StatusCode::OK);

	Ok(())
}

/// A server ACL that denies this server, or cannot be read, makes no room.
///
/// An ordinary one does, and so does an empty one, which is left out.
#[tracing::instrument(level = "debug", skip_all)]
async fn refuses_a_denying_acl(client: &Client<'_>) -> Result {
	let url = client.url("createRoom");
	let ours = client.services.globals.server_name();
	let with_acl = |content: Value| {
		let acl = json!({ "type": "m.room.server_acl", "content": content });

		json!({ "initial_state": [acl] })
	};

	let before = client.get("joined_rooms").await?;

	for content in [json!({ "allow": ["*"], "deny": [ours] }), json!({ "allow": 5 })] {
		let response = client.post_url(&url, &with_acl(content)).await?;

		refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;
	}

	assert_eq!(client.get("joined_rooms").await?, before, "a refused ACL left a room");

	for content in [json!({ "allow": ["*"], "deny": ["evil.example"] }), json!({})] {
		client.create_room(&with_acl(content)).await?;
	}

	Ok(())
}

fn with_version(mut body: Value, version: &str) -> Value {
	body["room_version"] = version.into();
	body
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "fixedts", TOKEN).await?;
	let client = Client { services, base, token: TOKEN };
	let room_id = client
		.create_room(&json!({ "fi.mau.origin_server_ts": TIMESTAMP }))
		.await?;

	let create = services
		.state_accessor
		.room_state_get(&room_id, &StateEventType::RoomCreate, "")
		.await?;

	let stored = u64::from(create.origin_server_ts);

	BoolExt::ok_or_else(stored == TIMESTAMP, || {
		err!("the create event carries {stored}, not the requested {TIMESTAMP}")
	})?;

	let latest = services
		.timeline
		.latest_pdu_in_room(&room_id)
		.await?
		.event_id;

	// The unprefixed spellings are the typed fields the prefixed ones alias.
	let repeated = json!({ "origin_server_ts": TIMESTAMP, "room_id": room_id });

	expect_refusal(&client, &repeated, "M_ROOM_IN_USE").await?;

	let same_timestamp = json!({ "fi.mau.origin_server_ts": TIMESTAMP });

	expect_refusal(&client, &same_timestamp, "M_ROOM_IN_USE").await?;

	let untouched = services
		.timeline
		.latest_pdu_in_room(&room_id)
		.await?
		.event_id;

	BoolExt::ok_or_else(untouched == latest, || {
		err!("a refused create appended {untouched} to the first room after {latest}")
	})?;

	let later = TIMESTAMP.saturating_add(1);
	let mismatched = json!({ "fi.mau.origin_server_ts": later, "fi.mau.room_id": "!notthehash" });

	expect_refusal(&client, &mismatched, "M_INVALID_PARAM").await?;

	// The refused create stored nothing, or this identical one would collide.
	client
		.create_room(&json!({ "fi.mau.origin_server_ts": later }))
		.await?;

	let future = json!({ "fi.mau.origin_server_ts": FUTURE });

	expect_refusal(&client, &future, "M_INVALID_PARAM").await?;

	retried_collision(services, &room_id).await
}

/// Rebuild the first room's create event as a server-owned create.
///
/// Its inputs hash to the taken ID, which a server-chosen timestamp reaches
/// only by chance, so the retry is driven through the same service call room
/// creation and upgrades make.
#[tracing::instrument(level = "debug", skip_all)]
async fn retried_collision(services: &Services, room_id: &RoomId) -> Result {
	let create = services
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomCreate, "")
		.await?;

	let latest = services
		.timeline
		.latest_pdu_in_room(room_id)
		.await?
		.event_id;

	let content: CanonicalJsonObject = create.get_content()?;
	let timestamp = Some(create.origin_server_ts());
	let retried = services
		.timeline
		.build_and_append_create_pdu_with(content, create.sender(), timestamp, Collision::Retry)
		.await?;

	let nonce = services
		.timeline
		.get_pdu(&retried)
		.await?
		.get_content::<CanonicalJsonObject>()?
		.remove("uwu.woof");

	let untouched = services
		.timeline
		.latest_pdu_in_room(room_id)
		.await?
		.event_id;

	BoolExt::ok_or_else(retried.as_str() != create.event_id().as_str(), || {
		err!("a retried create reused the taken ID {retried}")
	})?;

	BoolExt::ok_or_else(matches!(nonce, Some(CanonicalJsonValue::String(_))), || {
		err!("the retried create carries no nonce: {nonce:?}")
	})?;

	BoolExt::ok_or_else(untouched == latest, || {
		err!("a retried create appended {untouched} to the first room after {latest}")
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn expect_refusal(client: &Client<'_>, body: &Value, errcode: &str) -> Result {
	let response = client
		.post_url(&client.url("createRoom"), body)
		.await?;

	let status = response.status();
	let reply: Value = response.json().await?;
	let refused = status == StatusCode::BAD_REQUEST && field(&reply, "errcode")? == errcode;

	BoolExt::ok_or_else(refused, || err!("{body} answered {status} {reply}, not {errcode}"))
}
