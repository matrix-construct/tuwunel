//! `/sync` applies a filter's account data and presence sections.
//!
//! A first sync answers at once even when they leave it nothing to say.

#![cfg(test)]

mod client;
mod fixture;

#[path = "client/account.rs"]
mod account;

#[path = "client/get.rs"]
mod get;

#[expect(dead_code)] // Only the membership actions are used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/put.rs"]
mod put;

#[path = "client/query.rs"]
mod query;

#[path = "fixture/wait.rs"]
mod wait;

use std::{
	pin::pin,
	time::{Duration, Instant},
};

use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	itertools::Itertools,
	ruma::{RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	account::account,
	client::{Client, field},
	fixture::boot,
	query::query_path,
	wait::waiting,
};

const ALICE_TOKEN: &str = "sync-filter-sections-alice-access-token";
const BOB_TOKEN: &str = "sync-filter-sections-bob-access-token-00";
const NEWCOMER_TOKEN: &str = "sync-filter-sections-newcomer-access-token";

const FIRST: &str = "com.example.first";

// Its JSON needs escapes, so the type cannot be read as a plain slice.
const SECOND: &str = r#"com.example."second""#;

// Far below the wait each first sync allows.
const AT_ONCE: Duration = Duration::from_secs(5);

#[test]
fn sync_filter_sections() -> Result {
	boot("sync-filter-sections", ["client.sync.timeout_min=0"], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let (alice_id, alice) = account(services, base, "alice", ALICE_TOKEN).await?;
	let (bob_id, bob) = account(services, base, "bob", BOB_TOKEN).await?;
	let (_, newcomer) = account(services, base, "newcomer", NEWCOMER_TOKEN).await?;

	let public = json!({ "preset": "public_chat" });
	let room = alice.create_room(&public).await?;
	let left = alice.create_room(&public).await?;

	bob.act(&room, "join").await?;
	alice.set_all(&alice_id, None).await?;
	alice.set_all(&alice_id, Some(&room)).await?;
	alice.set_all(&alice_id, Some(&left)).await?;
	alice.act(&left, "leave").await?;

	account_data_passes_by_type(&alice, &alice_id, &room, &left).await?;
	a_deletion_passes_by_type(&alice, &alice_id, &room).await?;
	a_room_with_account_data_alone_is_sent(&alice, &alice_id, &room).await?;
	presence_passes_by_type(&alice, &bob, &bob_id).await?;
	a_first_sync_never_waits(&newcomer).await
}

/// Each section holds what its lists admit, in a joined room and a left one.
///
/// The push rules and the room's tags stand for a type outside the namespace.
#[tracing::instrument(level = "debug", skip_all)]
async fn account_data_passes_by_type(
	alice: &Client<'_>,
	alice_id: &UserId,
	room: &RoomId,
	left: &RoomId,
) -> Result {
	let (first, second, other) = (Some(FIRST), Some(SECOND), true);

	for (lists, first, second, other) in [
		(json!({}), first, second, other),
		(json!({ "types": [] }), None, None, false),
		(json!({ "not_types": ["*"] }), None, None, false),
		(json!({ "types": ["*"] }), first, second, other),
		(json!({ "types": ["com.example.*"] }), first, second, false),
		(json!({ "types": [FIRST] }), first, None, false),
		(json!({ "types": [SECOND] }), None, second, false),
		(json!({ "not_types": ["*.first"] }), None, second, other),
		(json!({ "senders": [alice_id] }), None, None, false),
		(json!({ "not_senders": [alice_id] }), first, second, other),
	] {
		let filter = json!({
			"account_data": lists,
			"room": { "include_leave": true, "account_data": lists },
		});

		let response = alice.sync(&filter, &[]).await?;
		let expect = |section: &Value, other_type| {
			assert_types(section, &lists, [first, second, other.then_some(other_type)]);
		};

		expect(&response["account_data"], "m.push_rules");
		expect(&response["rooms"]["join"][room.as_str()]["account_data"], "m.tag");
		expect(&response["rooms"]["leave"][left.as_str()]["account_data"], "m.tag");
	}

	for (lists, first, second, other) in [
		(json!({ "rooms": [] }), None, None, None),
		(json!({ "rooms": [left] }), None, None, None),
		(json!({ "not_rooms": [room] }), None, None, None),
		(json!({ "rooms": [room] }), first, second, Some("m.tag")),
		(json!({ "contains_url": true }), first, None, None),
		(json!({ "contains_url": false }), None, second, Some("m.tag")),
	] {
		let filter = json!({ "room": { "account_data": lists } });
		let response = alice.sync(&filter, &[]).await?;
		let section = &response["rooms"]["join"][room.as_str()]["account_data"];

		assert_types(section, &lists, [first, second, other]);
	}

	Ok(())
}

fn assert_types(section: &Value, lists: &Value, expected: [Option<&str>; 3]) {
	let expected = expected.into_iter().flatten().sorted();

	assert!(types(section).eq(expected), "{lists}: {section}");
}

/// A deletion reaches a client that asked for the type, as empty content.
///
/// A first sync leaves it out, since the client holds nothing to delete.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_deletion_passes_by_type(
	alice: &Client<'_>,
	alice_id: &UserId,
	room: &RoomId,
) -> Result {
	let before = alice.sync(&json!({}), &[]).await?;
	let since = field(&before, "next_batch")?;

	for room in [None, Some(room)] {
		for kind in [FIRST, SECOND] {
			alice
				.set(alice_id, room, kind, &json!({}))
				.await?;
		}
	}

	let lists = json!({ "types": [FIRST] });
	let filter = json!({ "account_data": lists, "room": { "account_data": lists } });
	let later = alice.sync(&filter, &[("since", since)]).await?;
	let first = alice.sync(&filter, &[]).await?;
	let deleted = json!({ "type": FIRST, "content": {} });

	for (response, expected) in [(&later, Some(&deleted)), (&first, None)] {
		for section in [response, &response["rooms"]["join"][room.as_str()]] {
			assert!(events(&section["account_data"]).eq(expected), "{response}");
		}
	}

	Ok(())
}

/// A room stays in the response for its account data when all else is hidden.
///
/// Some clients read nothing but the account data of a room.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_room_with_account_data_alone_is_sent(
	alice: &Client<'_>,
	alice_id: &UserId,
	room: &RoomId,
) -> Result {
	let nothing = json!({ "not_types": ["*"] });
	let hidden = json!({
		"account_data": nothing,
		"presence": nothing,
		"room": { "timeline": nothing, "state": nothing, "ephemeral": nothing },
	});

	let before = alice.sync(&hidden, &[]).await?;
	let since = field(&before, "next_batch")?;

	alice
		.set(alice_id, Some(room), FIRST, &json!({ "again": true }))
		.await?;

	let response = alice.sync(&hidden, &[("since", since)]).await?;
	let section = &response["rooms"]["join"][room.as_str()]["account_data"];

	assert!(types(section).eq([FIRST]), "{response}");

	Ok(())
}

/// Presence is one type of event, which the lists admit or not.
///
/// A `limit` hides none, since the next sync would pass over what it cut off.
#[tracing::instrument(level = "debug", skip_all)]
async fn presence_passes_by_type(
	alice: &Client<'_>,
	bob: &Client<'_>,
	bob_id: &UserId,
) -> Result {
	let online = json!({ "presence": "online", "status_msg": "here" });

	bob.put(&format!("presence/{bob_id}/status"), &online)
		.await?;

	for (lists, expected) in [
		(json!({}), true),
		(json!({ "types": ["m.presence"] }), true),
		(json!({ "types": ["m.pres*"] }), true),
		(json!({ "limit": 0 }), true),
		(json!({ "types": [] }), false),
		(json!({ "types": ["m.other"] }), false),
		(json!({ "not_types": ["*"] }), false),
		(json!({ "not_types": ["m.presence"] }), false),
		(json!({ "senders": [] }), false),
		(json!({ "senders": [bob_id] }), true),
		(json!({ "not_senders": [bob_id] }), false),
		(json!({ "senders": [bob_id], "not_senders": [bob_id] }), false),
	] {
		let filter = json!({ "presence": lists });
		let response = alice.sync(&filter, &[]).await?;
		let shown = events(&response["presence"]).any(|event| event["sender"] == bob_id.as_str());

		assert_eq!(shown, expected, "{lists}: {}", response["presence"]);
	}

	Ok(())
}

/// A first sync answers though the filter leaves it nothing to say.
///
/// The client needs the position it answers with. A later sync still waits,
/// here for the room its user creates.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_first_sync_never_waits(newcomer: &Client<'_>) -> Result {
	let nothing = json!({ "not_types": ["*"] });
	let hidden = json!({ "account_data": nothing, "presence": nothing });
	let hidden = hidden.to_string();
	let filter = ("filter", hidden.as_str());
	let wait = ("timeout", "20000");

	// A new device is a key change, which alone would answer the sync.
	newcomer
		.services
		.db
		.get("keychangeid_userid")?
		.clear()
		.await?;

	for query in [[filter].as_slice(), &[filter, wait]] {
		let started = Instant::now();
		let response = newcomer.get(&query_path("sync", query)?).await?;

		assert!(started.elapsed() < AT_ONCE, "a first sync waited: {query:?}");
		for section in ["account_data", "presence", "device_lists", "rooms"] {
			assert!(response.get(section).is_none(), "{section}: {response}");
		}
	}

	let first = newcomer
		.get(&query_path("sync", &[filter])?)
		.await?;

	let since = ("since", field(&first, "next_batch")?);
	let path = query_path("sync", &[filter, since, wait])?;
	let later = pin!(newcomer.get(&path));
	let later = waiting(later)
		.await
		.ok_or_else(|| err!("a later sync without news did not wait"))?;

	// The waiting sync is awaited whatever became of the room.
	let room = newcomer.create_room(&json!({})).await;
	let (response, room) = (later.await?, room?);

	assert!(
		response["rooms"]["join"]
			.get(room.as_str())
			.is_some(),
		"{response}"
	);

	Ok(())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn set_all(&self, user_id: &UserId, room: Option<&RoomId>) -> Result {
	let url = json!({ "url": null });

	self.set(user_id, room, FIRST, &url).await?;
	self.set(user_id, room, SECOND, &json!({ "a": 1 }))
		.await?;

	if room.is_some() {
		self.set(user_id, room, "m.tag", &json!({ "tags": { "u.a": {} } }))
			.await?;
	}

	Ok(())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn set(
	&self,
	user_id: &UserId,
	room: Option<&RoomId>,
	kind: &str,
	content: &Value,
) -> Result {
	let room = room
		.map(|room| format!("/rooms/{room}"))
		.unwrap_or_default();

	self.put(&format!("user/{user_id}{room}/account_data/{kind}"), content)
		.await
		.map(drop)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn sync(&self, filter: &Value, query: &[(&str, &str)]) -> Result<Value> {
	let filter = filter.to_string();
	let query: Vec<_> = [("timeout", "0"), ("filter", &filter)]
		.iter()
		.chain(query)
		.copied()
		.collect();

	self.get(&query_path("sync", &query)?).await
}

fn types(section: &Value) -> impl Iterator<Item = &str> {
	events(section)
		.filter_map(|event| event["type"].as_str())
		.sorted()
}

fn events(section: &Value) -> impl Iterator<Item = &Value> {
	section["events"].as_array().into_iter().flatten()
}
