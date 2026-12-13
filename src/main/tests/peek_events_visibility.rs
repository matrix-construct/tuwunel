#![cfg(test)]

use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	ruma::{OwnedRoomId, RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	fixture::boot,
	member_event::is_member_event,
	query::query_path,
};

mod client;
mod fixture;

#[path = "client/query.rs"]
mod query;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "client/put.rs"]
mod put;

#[path = "client/get.rs"]
mod get;

#[path = "client/event.rs"]
mod event;

#[path = "client/state.rs"]
mod state;

#[path = "client/member_event.rs"]
#[expect(dead_code)]
mod member_event;
#[path = "client/membership.rs"]
mod membership;

const OWNER_TOKEN: &str = "peek-events-visibility-owner-access-token";
const MEMBER_TOKEN: &str = "peek-events-visibility-member-access-token";
const STRANGER_TOKEN: &str = "peek-events-visibility-stranger-access-token";

/// The room event stream serves only events the requester may see.
///
/// A member reads nothing from before its history visibility admits it, apart
/// from its own membership event that does. A removed member is refused
/// outright, and a peek into a world-readable room skips what came before it
/// became world-readable. Without a `from` token the stream starts now.
#[test]
fn room_event_stream_honours_history_visibility() -> Result {
	boot("peek-events-visibility", ["client.sync.timeout_min=0"], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "peekowner", OWNER_TOKEN).await?;

	register(services, "peekstranger", STRANGER_TOKEN).await?;

	let member_id = register(services, "peekmember", MEMBER_TOKEN).await?;

	let owner = Client { services, base, token: OWNER_TOKEN };
	let member = Client { services, base, token: MEMBER_TOKEN };
	let stranger = Client { services, base, token: STRANGER_TOKEN };

	member_reads_from_its_invite(&owner, &member, &member_id).await?;
	member_sees_its_own_join(&owner, &owner_id, &member, &member_id).await?;
	member_sees_its_own_uninvited_join(&owner, &member, &member_id).await?;
	banned_member_is_refused(&owner, &member, &member_id).await?;
	peek_skips_history_before_world_readable(&owner, &member, &stranger).await
}

/// A member of an `invited` room reads its stream from the invite onward.
///
/// An invitee is refused until it joins. The same room covers the token
/// handling: a malformed one is refused, and an absent one waits for events
/// newer than the request.
async fn member_reads_from_its_invite(
	owner: &Client<'_>,
	member: &Client<'_>,
	member_id: &UserId,
) -> Result {
	let room_id = owner
		.create_room_with_history("private_chat", "invited")
		.await?;

	say(owner, &room_id, "before-invite").await?;

	owner
		.act_on(&room_id, "invite", member_id)
		.await?;

	let invited = member.events(&room_id, None).await?;

	assert_eq!(invited.status(), StatusCode::FORBIDDEN);

	member.act(&room_id, "join").await?;
	say(owner, &room_id, "after-join").await?;

	let replay = member.page(&room_id, Some("0")).await?;

	assert_eq!(bodies(&replay), ["after-join"]);
	assert_eq!(memberships(&replay, member_id), ["invite", "join"]);

	let malformed = member
		.events(&room_id, Some("not-a-token"))
		.await?;

	assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);

	let idle = member.page(&room_id, None).await?;

	assert!(
		idle.get("chunk")
			.and_then(Value::as_array)
			.is_none_or(Vec::is_empty)
	);

	let end = field(&idle, "end")?;

	say(owner, &room_id, "live").await?;

	let live = member.page(&room_id, Some(end)).await?;

	assert_eq!(bodies(&live), ["live"]);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn say(client: &Client<'_>, room: &RoomId, body: &str) -> Result {
	client.send_text(room, body, body).await.map(drop)
}

/// A member of a `joined` room sees its own join but none of the history sent
/// under that setting before it.
///
/// The join is admitted by the membership it sets. Its invite is not admitted,
/// since an invite does not satisfy `joined` history. The owner's rename is not
/// admitted either, since only the member's own events are judged by their
/// outcome. The room's opening events predate the `joined` setting and stay
/// visible.
async fn member_sees_its_own_join(
	owner: &Client<'_>,
	owner_id: &UserId,
	member: &Client<'_>,
	member_id: &UserId,
) -> Result {
	let room_id = owner
		.create_room_with_history("private_chat", "joined")
		.await?;

	say(owner, &room_id, "before-own-join").await?;

	let rename = json!({ "membership": "join", "displayname": "renamed-before-own-join" });

	owner
		.put_state(&room_id, "m.room.member", owner_id.as_str(), &rename)
		.await?;

	owner.admit(&room_id, member, member_id).await?;

	let replay = member.page(&room_id, Some("0")).await?;

	assert!(!bodies(&replay).contains(&"before-own-join"));
	assert_eq!(memberships(&replay, owner_id), ["join"]);
	assert_eq!(memberships(&replay, member_id), ["join"]);

	Ok(())
}

/// A member joining an `invited` room without an invite sees its own join.
///
/// Its membership before the join admits nothing under `invited` history, so
/// only the membership the join sets can admit it. The single-event lookup
/// serves the join through its own room and refuses it through another room
/// the member belongs to.
async fn member_sees_its_own_uninvited_join(
	owner: &Client<'_>,
	member: &Client<'_>,
	member_id: &UserId,
) -> Result {
	let room_id = owner
		.create_room_with_history("public_chat", "invited")
		.await?;

	say(owner, &room_id, "before-uninvited-join").await?;

	member.act(&room_id, "join").await?;

	let replay = member.page(&room_id, Some("0")).await?;

	assert!(!bodies(&replay).contains(&"before-uninvited-join"));
	assert_eq!(memberships(&replay, member_id), ["join"]);

	let join_id = member_events(&replay, member_id)
		.find_map(|event| event["event_id"].as_str())
		.ok_or_else(|| err!("page omitted the member's join"))?;

	let elsewhere = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	member.act(&elsewhere, "join").await?;

	let own_room = event(member, &room_id, join_id).await?;

	let other_room = event(member, &elsewhere, join_id).await?;

	assert_eq!(own_room.status(), StatusCode::OK);
	assert_eq!(other_room.status(), StatusCode::NOT_FOUND);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn event(client: &Client<'_>, room: &RoomId, event: &str) -> Result<Response> {
	let path = format!("rooms/{room}/event/{event}");

	client.get_url(&client.url(&path)).await
}

/// A member banned from a `shared` room may no longer stream it.
///
/// Its retained once-joined record must not stand in for a peek, since the
/// stream would otherwise keep delivering the room's new events.
async fn banned_member_is_refused(
	owner: &Client<'_>,
	member: &Client<'_>,
	member_id: &UserId,
) -> Result {
	let room_id = owner.create_private_room().await?;

	owner.admit(&room_id, member, member_id).await?;
	owner.act_on(&room_id, "ban", member_id).await?;

	let refused = member.events(&room_id, None).await?;

	assert_eq!(refused.status(), StatusCode::FORBIDDEN);

	Ok(())
}

/// A peek into a room sees only what was sent while it was world-readable.
///
/// The room starts `shared`, so the message sent before the switch stays
/// hidden from a stranger. A former member who was joined when it was sent is
/// refused it too, since a peek is served as a room preview.
async fn peek_skips_history_before_world_readable(
	owner: &Client<'_>,
	member: &Client<'_>,
	stranger: &Client<'_>,
) -> Result {
	let room_id = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	member.act(&room_id, "join").await?;

	say(owner, &room_id, "before-world-readable").await?;

	member.act(&room_id, "leave").await?;

	owner
		.put_state(
			&room_id,
			"m.room.history_visibility",
			"",
			&json!({ "history_visibility": "world_readable" }),
		)
		.await?;

	say(owner, &room_id, "world-readable").await?;

	let stranger_peek = stranger.page(&room_id, Some("0")).await?;

	assert_eq!(bodies(&stranger_peek), ["world-readable"]);
	assert!(opens_history(&stranger_peek));

	let former_peek = member.page(&room_id, Some("0")).await?;

	assert_eq!(bodies(&former_peek), ["world-readable"]);
	assert!(opens_history(&former_peek));

	Ok(())
}

/// Create a room from a preset with its history visibility set from the start.
///
/// The setting lands among the room's opening state, so those opening events
/// were sent under `shared` and only what follows falls under the setting.
#[implement(Client, params = "<'_>")]
async fn create_room_with_history(
	&self,
	preset: &str,
	history_visibility: &str,
) -> Result<OwnedRoomId> {
	self.create_room(&json!({
		"preset": preset,
		"initial_state": [{
			"type": "m.room.history_visibility",
			"state_key": "",
			"content": { "history_visibility": history_visibility },
		}],
	}))
	.await
}

/// Read one page of the room's event stream as this user.
///
/// A non-success status is the error, so the caller only sees an accepted
/// page.
#[implement(Client, params = "<'_>")]
async fn page(&self, room_id: &RoomId, from: Option<&str>) -> Result<Value> {
	self.get(&events_path(room_id, from)?).await
}

/// Request one page of the room's event stream without waiting.
///
/// The server boots with no minimum timeout, so a zero timeout answers at once
/// with whatever is already there. The status stays the caller's to judge.
#[implement(Client, params = "<'_>")]
async fn events(&self, room_id: &RoomId, from: Option<&str>) -> Result<Response> {
	self.get_url(&self.url(&events_path(room_id, from)?))
		.await
}

fn events_path(room_id: &RoomId, from: Option<&str>) -> Result<String> {
	let query = [("room_id", Some(room_id.as_str())), ("timeout", Some("0")), ("from", from)];

	query_path("events", &query)
}

/// The message bodies a page carries, in stream order.
///
/// Events without a string `content.body`, state events among them, are
/// skipped.
fn bodies(page: &Value) -> Vec<&str> {
	chunk(page)
		.filter_map(|event| event.pointer("/content/body"))
		.filter_map(Value::as_str)
		.collect()
}

/// The memberships a page's member events set for one user, in stream order.
///
/// A profile change repeats the membership it keeps, so a renamed member shows
/// `join` once per rename as well as for the join itself.
fn memberships<'a>(page: &'a Value, user_id: &UserId) -> Vec<&'a str> {
	member_events(page, user_id)
		.filter_map(|event| event.pointer("/content/membership"))
		.filter_map(Value::as_str)
		.collect()
}

/// The member events a page carries about one user, in stream order.
///
/// Events about any other user, and every non-member event, are skipped.
fn member_events<'a>(page: &'a Value, user_id: &UserId) -> impl Iterator<Item = &'a Value> {
	chunk(page).filter(move |event| is_member_event(event, user_id))
}

/// Whether a page carries the event that made the room world-readable.
///
/// The state before that event was not world-readable, yet a peek must see it.
fn opens_history(page: &Value) -> bool {
	chunk(page).any(|event| {
		event["type"] == "m.room.history_visibility"
			&& event["content"]["history_visibility"] == "world_readable"
	})
}

/// The events a page carries, in stream order.
///
/// A page whose chunk is absent, which the server sends for an empty one,
/// carries none.
fn chunk(page: &Value) -> impl Iterator<Item = &Value> {
	page["chunk"].as_array().into_iter().flatten()
}
