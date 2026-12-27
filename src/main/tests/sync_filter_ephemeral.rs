//! `/sync` applies a filter's ephemeral section to typing and receipts.
//!
//! What a client hides costs it nothing else: the unread counts, the wait for a
//! message and the presence that goes out with typing all stay as they were.

#![cfg(test)]

mod client;
mod fixture;

#[path = "client/account.rs"]
mod account;

#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/put.rs"]
mod put;

#[path = "client/query.rs"]
mod query;

#[path = "client/sync.rs"]
mod sync;

use std::time::{Duration, Instant};

use futures::{FutureExt, future::join};
use serde_json::{Map, Value, json};
use tokio::time::sleep;
use tuwunel_core::{
	Result, err, implement,
	itertools::Itertools,
	ruma::{EventId, OwnedRoomId, OwnedUserId, RoomId, UserId},
	utils::BoolExt,
};
use tuwunel_service::Services;

use self::{
	account::account,
	client::{Client, field, poll_until},
	fixture::boot,
	query::query_path,
	sync::joined_room,
};

const ALICE_TOKEN: &str = "sync-filter-ephemeral-alice-access-token";
const BOB_TOKEN: &str = "sync-filter-ephemeral-bob-access-token-00";
const CAROL_TOKEN: &str = "sync-filter-ephemeral-carol-access-token";

const COUNT_DEADLINE: Duration = Duration::from_secs(5);

// Long enough for a sync that typing or a receipt answers to have done so.
const SETTLE: Duration = Duration::from_millis(500);

// Well short of the time the sync offers to wait.
const WOKEN: Duration = Duration::from_secs(10);

/// A room of three, whose first user syncs.
///
/// The others give that user typing notices, receipts and messages to see.
struct Scene<'a> {
	alice: Client<'a>,
	bob: Client<'a>,
	carol: Client<'a>,
	alice_id: OwnedUserId,
	bob_id: OwnedUserId,
	carol_id: OwnedUserId,
	room: OwnedRoomId,
}

#[test]
fn sync_filter_ephemeral() -> Result {
	boot("sync-filter-ephemeral", ["client.sync.timeout_min=0"], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let (alice_id, alice) = account(services, base, "alice", ALICE_TOKEN).await?;
	let (bob_id, bob) = account(services, base, "bob", BOB_TOKEN).await?;
	let (carol_id, carol) = account(services, base, "carol", CAROL_TOKEN).await?;
	let room = alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	bob.act(&room, "join").await?;
	carol.act(&room, "join").await?;

	let scene = Scene {
		alice,
		bob,
		carol,
		alice_id,
		bob_id,
		carol_id,
		room,
	};

	each_list_applies(&scene).await?;
	a_hidden_receipt_loads_no_member(&scene).await?;
	hidden_events_end_no_wait(&scene).await?;
	a_hidden_receipt_still_clears_the_count(services, &scene).await?;
	typing_still_brings_presence(&scene).await
}

/// Typing and receipts, private ones among them, pass by type, room and user.
///
/// Two others type and read, and the syncing user reads in private.
#[tracing::instrument(level = "debug", skip_all)]
async fn each_list_applies(
	Scene {
		alice,
		bob,
		carol,
		alice_id,
		bob_id,
		carol_id,
		room,
	}: &Scene<'_>,
) -> Result {
	let since = &alice.position().await?;
	let message = alice.send_text(room, "read", "read me").await?;

	// A user has read their own message, so the private receipt needs another's.
	let answer = bob.send_text(room, "answer", "read me").await?;

	for (reader, reader_id) in [(bob, bob_id), (carol, carol_id)] {
		reader.read(room, "m.read", &message).await?;
		reader.types(room, reader_id).await?;
	}

	alice
		.read(room, "m.read.private", &answer)
		.await?;

	let elsewhere = "!elsewhere:localhost";
	let typists: &[_] = &[bob_id, carol_id];
	let readers: &[_] = &[alice_id, bob_id, carol_id];

	for (lists, typing, reading) in [
		(json!({}), Some(typists), readers),
		(json!({ "types": ["m.*"] }), Some(typists), readers),
		(json!({ "rooms": [room] }), Some(typists), readers),
		(json!({ "contains_url": false }), Some(typists), readers),
		(json!({ "types": ["m.typing"] }), Some(typists), &[]),
		(json!({ "types": ["m.receipt"] }), None, readers),
		(json!({ "not_types": ["m.typing"] }), None, readers),
		(json!({ "not_senders": [bob_id] }), Some(&[carol_id]), &[alice_id, carol_id]),
		(json!({ "senders": [carol_id] }), Some(&[carol_id]), &[carol_id]),
		// An empty notice says that nobody the client asked for is typing.
		(json!({ "senders": [alice_id] }), Some(&[]), &[alice_id]),
		(json!({ "not_senders": [alice_id] }), Some(typists), typists),
		(json!({ "types": [] }), None, &[]),
		(json!({ "not_types": ["*"] }), None, &[]),
		(json!({ "rooms": [] }), None, &[]),
		(json!({ "rooms": [elsewhere] }), None, &[]),
		(json!({ "not_rooms": [room] }), None, &[]),
		(json!({ "senders": [] }), None, &[]),
		(json!({ "contains_url": true }), None, &[]),
	] {
		let filter = json!({ "room": { "ephemeral": lists } });
		let response = alice.sync_since(since, &filter, "0").await?;
		let events = &joined_room(&response, room)?["ephemeral"]["events"];

		assert_eq!(typing_users(events), typing.map(|users| json!(users)), "{lists}: {events}");
		assert!(
			receipt_users(events).eq(reading.iter().map(|user| user.as_str())),
			"{lists}: {events}"
		);
	}

	Ok(())
}

/// A receipt brings its reader's member event only when the client gets it.
///
/// A hidden receipt leaves its reader's membership due in a later sync.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_hidden_receipt_loads_no_member(scene: &Scene<'_>) -> Result {
	let Scene { alice, carol, room, .. } = scene;

	let since = &alice.position().await?;
	let message = alice.send_text(room, "lazy", "read me").await?;

	carol.read(room, "m.read", &message).await?;

	for (types, expected) in [(json!([]), false), (json!(["m.receipt"]), true)] {
		let filter = json!({ "room": {
			"state": { "lazy_load_members": true },
			"ephemeral": { "types": types },
		} });

		let response = alice.sync_since(since, &filter, "0").await?;
		let state = &joined_room(&response, room)?["state"]["events"];
		let loaded = state
			.as_array()
			.into_iter()
			.flatten()
			.any(|event| event["state_key"] == scene.carol_id.as_str());

		assert_eq!(loaded, expected, "receipts {types}: {response}");
	}

	Ok(())
}

/// A waiting sync answers for the message, not for what it hides before it.
///
/// Its position passes the hidden events, which no later sync then repeats.
#[tracing::instrument(level = "debug", skip_all)]
async fn hidden_events_end_no_wait(scene: &Scene<'_>) -> Result {
	let Scene { alice, bob, room, .. } = scene;
	let earlier = alice
		.send_text(room, "earlier", "earlier")
		.await?;

	let since = &alice.position().await?;
	let hidden = json!({
		"presence": { "types": [] },
		"room": { "ephemeral": { "types": [] } },
	});

	let activity = async {
		bob.types(room, &scene.bob_id).await?;
		bob.read(room, "m.read", &earlier).await?;
		sleep(SETTLE).await;
		bob.send_text(room, "awaited", "awaited").await
	};

	let waiting = alice.sync_since(since, &hidden, "20000");
	let started = Instant::now();
	let (response, message) = join(waiting, activity).await;
	let (response, message) = (response?, message?);

	assert!(started.elapsed() < WOKEN, "the message did not wake the sync");

	holds_only(&response, room, &message)?;

	let since = field(&response, "next_batch")?;
	let next = bob.send_text(room, "next", "next").await?;
	let response = alice.sync_since(since, &json!({}), "0").await?;

	holds_only(&response, room, &next)
}

fn holds_only(response: &Value, room: &RoomId, message: &EventId) -> Result {
	let joined = joined_room(response, room)?;
	let hidden = &joined["ephemeral"]["events"];

	assert_eq!(joined["timeline"]["events"][0]["event_id"], message.as_str(), "{response}");
	assert_eq!(hidden.as_array().map_or(0, Vec::len), 0, "{response}");

	Ok(())
}

/// A client that wants presence is woken by the typing it hides.
///
/// Presence wakes no sync itself; it goes out with the next one that wakes.
#[tracing::instrument(level = "debug", skip_all)]
async fn typing_still_brings_presence(scene: &Scene<'_>) -> Result {
	let Scene { alice, bob, carol, room, .. } = scene;

	let bob_id = &scene.bob_id;
	let since = &alice.position().await?;
	let hidden = json!({ "room": { "ephemeral": { "types": [] } } });
	let status = json!({ "presence": "online", "status_msg": "typing soon" });

	let activity = async {
		sleep(SETTLE).await;
		bob.put(&format!("presence/{bob_id}/status"), &status)
			.await?;

		carol.types(room, &scene.carol_id).await
	};

	let waiting = alice.sync_since(since, &hidden, "20000");
	let started = Instant::now();
	let (response, typed) = join(waiting, activity).await;
	let response = response?;

	typed?;
	assert!(started.elapsed() < WOKEN, "typing did not wake a sync that wants presence");

	let sender = &response["presence"]["events"][0]["sender"];

	assert_eq!(sender, bob_id.as_str(), "{response}");

	Ok(())
}

/// The user's own receipt resets the count though the filter hides receipts.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_hidden_receipt_still_clears_the_count(
	services: &Services,
	scene: &Scene<'_>,
) -> Result {
	let Scene { alice, bob, room, .. } = scene;
	let message = bob.send_text(room, "unread", "unread").await?;

	count_settles(services, scene, |count| count > 0).await?;

	let since = &alice.position().await?;

	alice.read(room, "m.read", &message).await?;
	count_settles(services, scene, |count| count == 0).await?;

	let hidden = json!({ "room": { "ephemeral": { "types": [] } } });
	let response = alice.sync_since(since, &hidden, "0").await?;
	let joined = joined_room(&response, room)?;

	assert_eq!(joined["unread_notifications"]["notification_count"], 0, "{response}");

	Ok(())
}

/// Waits for the syncing user's notification count to be as expected.
///
/// The server counts a message or a receipt after it has answered for it, so a
/// sync sent at once could miss the change.
#[tracing::instrument(level = "debug", skip_all)]
async fn count_settles(
	services: &Services,
	Scene { alice_id, room, .. }: &Scene<'_>,
	expected: fn(u64) -> bool,
) -> Result {
	let settled = async || {
		services
			.pusher
			.notification_count(alice_id, room)
			.map(expected)
			.await
	};

	poll_until(COUNT_DEADLINE, settled)
		.map(BoolExt::into_option)
		.await
		.ok_or_else(|| err!("the notification count did not settle"))
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn position(&self) -> Result<String> {
	let response = self.get("sync?timeout=0").await?;

	field(&response, "next_batch").map(ToOwned::to_owned)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn sync_since(&self, since: &str, filter: &Value, timeout: &str) -> Result<Value> {
	let query = [("since", since), ("filter", &filter.to_string()), ("timeout", timeout)];

	self.get(&query_path("sync", &query)?).await
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn read(&self, room: &RoomId, kind: &str, event_id: &EventId) -> Result {
	self.post(&format!("rooms/{room}/receipt/{kind}/{event_id}"), &json!({}))
		.await
		.map(drop)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn types(&self, room: &RoomId, user_id: &UserId) -> Result {
	let typing = json!({ "typing": true, "timeout": 60_000 });

	self.put(&format!("rooms/{room}/typing/{user_id}"), &typing)
		.await
		.map(drop)
}

fn typing_users(events: &Value) -> Option<Value> {
	content_of(events, "m.typing")
		.map(|content| content["user_ids"].clone())
		.next()
}

fn receipt_users(events: &Value) -> impl Iterator<Item = &str> {
	content_of(events, "m.receipt")
		.filter_map(Value::as_object)
		.flat_map(Map::values)
		.filter_map(Value::as_object)
		.flat_map(Map::values)
		.filter_map(Value::as_object)
		.flat_map(|users| users.keys().map(String::as_str))
		.sorted()
}

fn content_of<'a>(events: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
	events
		.as_array()
		.into_iter()
		.flatten()
		.filter(move |event| event["type"] == kind)
		.map(|event| &event["content"])
}
