#![cfg(test)]

use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	fixture::boot,
};

mod client;
mod fixture;
mod sliding_sync;

#[path = "client/event.rs"]
mod event;

#[path = "client/membership.rs"]
mod membership;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "client/put.rs"]
mod put;

const OWNER_TOKEN: &str = "sync-v5-joined-only-owner-access-token";
const MEMBER_TOKEN: &str = "sync-v5-joined-only-member-access-token";
const BANNED_TOKEN: &str = "sync-v5-joined-only-banned-access-token";
const KICKED_TOKEN: &str = "sync-v5-joined-only-kicked-access-token";
const INVITED_TOKEN: &str = "sync-v5-joined-only-invited-access-token";

// Both tests boot at once, so each caps its workers under the shared thread limit.
const POOL_CAP: &str = "database.pool.max_workers=64";

// The trailing comma passes a client's loose check but is no part of a user ID.
const TYPO: &str = "@typo:example.org,";

type User<'a> = (OwnedUserId, Client<'a>);

/// Receipts and typing reach a room subscription only while its user is joined.
///
/// A banned, a kicked and an invited user subscribe to the room with both
/// extensions on and receive neither, not even the banned user's own private
/// read receipt. The banned and invited users still receive neither after
/// fresh activity, while a joined member receives both each time. Once the
/// invited user joins, its next request carries the receipt withheld before it
/// joined.
#[test]
fn receipts_and_typing_need_a_join() -> Result {
	boot(
		"sync-v5-joined-only-ephemeral",
		["logging.enable=false", "rooms.forget_forced_upon_leave=false", POOL_CAP],
		exercise,
	)
}

/// A bad entry in an ignore list neither hides a room nor lifts the list.
///
/// A member whose list holds only the bad entry opens a connection and gets the
/// room with the owner's receipt. Once the list names the owner beside it, a
/// new connection still carries the room, without that receipt.
#[test]
fn a_bad_ignore_entry_keeps_the_room() -> Result {
	boot("sync-v5-bad-ignore-entry", ["logging.enable=false", POOL_CAP], bad_ignore_entry)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let ((owner_id, owner), (member_id, member), room) = shared_room(services, base).await?;
	let (banned_id, banned) = user(services, base, "banned", BANNED_TOKEN).await?;
	let (kicked_id, kicked) = user(services, base, "kicked", KICKED_TOKEN).await?;
	let (invited_id, invited) = user(services, base, "invited", INVITED_TOKEN).await?;

	owner.admit(&room, &banned, &banned_id).await?;
	owner.admit(&room, &kicked, &kicked_id).await?;
	owner.act_on(&room, "invite", &invited_id).await?;

	let before = owner.send_text(&room, "before", "before").await?;

	mark(&banned, &room, "m.read.private", &before).await?;

	owner.act_on(&room, "ban", &banned_id).await?;
	owner.act_on(&room, "kick", &kicked_id).await?;

	let subscription = subscription(&room);
	let id = room.as_str();
	let first = activity(&owner, &room, "first", &owner, &owner_id).await?;
	let joined = open(&member, &subscription, id).await?;

	assert_delivered(&joined, id, &first, &owner_id);
	assert_withheld(&open(&kicked, &subscription, id).await?, id, "kicked");

	let invite = open(&invited, &subscription, id).await?;

	assert_withheld(&invite, id, "invited");

	let opened = open(&banned, &subscription, id).await?;

	assert_withheld(&opened, id, "banned");

	let second = activity(&owner, &room, "second", &member, &member_id).await?;

	assert_withheld(&resume(&banned, &subscription, &opened).await?, id, "banned, resumed");

	let invite = resume(&invited, &subscription, &invite).await?;

	assert_withheld(&invite, id, "invited, resumed");
	invited.act(&room, "join").await?;

	let entered = resume(&invited, &subscription, &invite).await?;

	assert_receipt(&entered, id, &second, "invited, joined");

	let joined = resume(&member, &subscription, &joined).await?;

	assert_delivered(&joined, id, &second, &member_id);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn bad_ignore_entry(services: &Services, base: &str) -> Result {
	let ((owner_id, owner), (member_id, member), room) = shared_room(services, base).await?;
	let marked = owner.send_text(&room, "marked", "marked").await?;

	mark(&owner, &room, "m.read", &marked).await?;

	let subscription = subscription(&room);
	let id = room.as_str();
	let list = format!("user/{member_id}/account_data/m.ignored_user_list");

	member
		.put(&list, &json!({"ignored_users": {TYPO: {}}}))
		.await?;

	let reply = open(&member, &subscription, id).await?;

	assert_receipt(&reply, id, &marked, "member");

	member
		.put(&list, &json!({"ignored_users": {TYPO: {}, owner_id.as_str(): {}}}))
		.await?;

	let reply = open(&member, &subscription, id).await?;

	assert_withheld(&reply, id, "member ignoring the owner");

	Ok(())
}

/// An owner's private room with a member joined to it.
#[tracing::instrument(level = "debug", skip_all)]
async fn shared_room<'a>(
	services: &'a Services,
	base: &'a str,
) -> Result<(User<'a>, User<'a>, OwnedRoomId)> {
	let (owner_id, owner) = user(services, base, "owner", OWNER_TOKEN).await?;
	let (member_id, member) = user(services, base, "member", MEMBER_TOKEN).await?;
	let room = owner.create_private_room().await?;

	owner.admit(&room, &member, &member_id).await?;

	Ok(((owner_id, owner), (member_id, member), room))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn user<'a>(
	services: &'a Services,
	base: &'a str,
	localpart: &str,
	token: &'a str,
) -> Result<User<'a>> {
	let user_id = register(services, localpart, token).await?;

	Ok((user_id, Client { services, base, token }))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn mark(client: &Client<'_>, room: &RoomId, receipt: &str, event: &EventId) -> Result {
	client
		.post(&format!("rooms/{room}/receipt/{receipt}/{event}"), &json!({}))
		.await
		.map(drop)
}

fn subscription(room: &RoomId) -> Value {
	json!({
		"conn_id": "joined-only",
		"room_subscriptions": {room.as_str(): {"timeline_limit": 1}},
		"extensions": {
			"receipts": {"enabled": true, "rooms": [room]},
			"typing": {"enabled": true, "rooms": [room]},
		},
	})
}

/// The owner sends a message and marks it read, then the typist starts typing.
///
/// The returned event is the one the receipt marks.
#[tracing::instrument(level = "debug", skip_all)]
async fn activity(
	owner: &Client<'_>,
	room: &RoomId,
	txn_id: &str,
	typist: &Client<'_>,
	typist_id: &UserId,
) -> Result<OwnedEventId> {
	let event = owner.send_text(room, txn_id, txn_id).await?;

	mark(owner, room, "m.read", &event).await?;

	typist
		.put(
			&format!("rooms/{room}/typing/{typist_id}"),
			&json!({"typing": true, "timeout": 30000}),
		)
		.await?;

	Ok(event)
}

/// Opens a connection with the subscription and checks the room is in the
/// reply.
///
/// A room absent from the reply would make every missing extension vacuous,
/// so the check keeps each later assertion about the room's own delivery.
#[tracing::instrument(level = "debug", skip_all)]
async fn open(client: &Client<'_>, subscription: &Value, room: &str) -> Result<Value> {
	let reply = client.sliding_sync(None, 0, subscription).await?;

	assert!(reply["rooms"].get(room).is_some(), "room missing from the reply: {reply}");

	Ok(reply)
}

fn assert_delivered(reply: &Value, room: &str, event: &EventId, typist: &UserId) {
	let [_, typing] = ephemeral(reply, room);
	let typing = typing
		.and_then(|typing| typing["content"]["user_ids"].as_array())
		.is_some_and(|users| {
			users
				.iter()
				.any(|user| user.as_str() == Some(typist.as_str()))
		});

	assert_receipt(reply, room, event, "member");
	assert!(typing, "member lost typing: {reply}");
}

fn assert_withheld(reply: &Value, room: &str, user: &str) {
	assert_eq!(ephemeral(reply, room), [None, None], "{user} got receipts or typing: {reply}");
}

/// Resumes a connection at the position its previous reply handed out.
///
/// The request does not wait for activity, so it answers at once with what the
/// position owes.
#[tracing::instrument(level = "debug", skip_all)]
async fn resume(client: &Client<'_>, subscription: &Value, previous: &Value) -> Result<Value> {
	client
		.sliding_sync(Some(field(previous, "pos")?), 0, subscription)
		.await
}

fn assert_receipt(reply: &Value, room: &str, event: &EventId, user: &str) {
	let [receipts, _] = ephemeral(reply, room);
	let receipt = receipts.and_then(|receipts| receipts["content"].get(event.as_str()));

	assert!(receipt.is_some(), "{user} lost the receipt: {reply}");
}

/// The room's receipts and typing in a reply, in that order.
///
/// Each is `None` when the reply carries nothing of that extension for the
/// room, so a reply withholding both compares equal to `[None, None]`.
fn ephemeral<'a>(reply: &'a Value, room: &str) -> [Option<&'a Value>; 2] {
	["receipts", "typing"].map(|extension| reply["extensions"][extension]["rooms"].get(room))
}
