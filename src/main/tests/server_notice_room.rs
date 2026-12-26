//! A user has one room for server notices, whatever becomes of their tags.
//!
//! The room's creation event names the recipient. One that names nobody, as in
//! rooms of earlier releases, leaves it to the recipient's `m.server_notice` tag.

#![cfg(test)]
#![cfg(feature = "synapse_admin")]

mod client;
mod fixture;

#[path = "client/admin_api.rs"]
mod admin_api;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/get.rs"]
mod get;

#[path = "client/membership.rs"]
#[expect(dead_code, reason = "A user is invited without joining.")]
mod membership;

#[path = "client/put.rs"]
mod put;

#[path = "client/refused.rs"]
mod refused;

#[path = "fixture/wait.rs"]
mod wait;

use std::{pin::pin, slice::from_ref};

use futures::{StreamExt, future::join};
use reqwest::{Method, StatusCode};
use serde_json::{Value, from_str, json};
use tuwunel_core::{
	Err, Result, implement,
	ruma::{EventId, OwnedRoomId, OwnedUserId, RoomId, UserId, events::StateEventType},
};
use tuwunel_matrix::Event;
use tuwunel_service::{Services, users::NewDevice};

use self::{
	client::{Client, accepted, field, register},
	fixture::boot,
	membership::room_path,
	refused::refused,
	wait::waiting,
};

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
}

const ADMIN_TOKEN: &str = "notice-room-admin-access-token-0000000";
const SERVER_TOKEN: &str = "notice-room-server-access-token-000000";

#[test]
fn server_notice_room() -> Result {
	let options = ["logging.enable=false", "registration.grant_admin_to_first_user=false"];

	boot("server-notice-room", options, async |services, base| {
		let site = Site { services, base };
		let admin = register(services, "notice_admin", ADMIN_TOKEN).await?;
		let device = NewDevice {
			access_token: Some(SERVER_TOKEN),
			..Default::default()
		};

		services.admin.make_user_admin(&admin).await?;
		services
			.users
			.create_device(&services.globals.server_user, device)
			.await?;

		removed_tag(site).await?;
		unreadable_tags(site).await?;
		another_user(site).await?;
		tagged_by_hand(site).await?;
		first_notices_together(site).await
	})
}

/// Without its tag the room still cannot be rejected and takes the next notice.
///
/// That notice puts the tag back, by which clients know the room.
#[tracing::instrument(level = "debug", skip_all)]
async fn removed_tag(site: Site<'_>) -> Result {
	let (alice, client) = site
		.registered("alice", "notice-room-alice-access-token-0000000")
		.await?;

	let room = site.notify(&alice).await?;
	let create = site
		.services
		.state_accessor
		.room_state_get(&room, &StateEventType::RoomCreate, "")
		.await?
		.get_content_as_value();

	assert_eq!(create, json!({ "room_version": "11", "org.tuwunel.server_notice": alice }));
	assert_eq!(tags(&client, &alice, &room).await?, json!({ "m.server_notice": {} }));

	let tag = client.url(&format!("{}/m.server_notice", tags_path(&alice, &room)));
	let removed = client
		.request(Method::DELETE, &tag, &json!({}))
		.await?;

	accepted(removed).await?;
	assert_eq!(tags(&client, &alice, &room).await?, json!({}));
	cannot_reject(&client, &room).await?;
	site.notify_in(&alice, &room).await?;
	assert_eq!(tags(&client, &alice, &room).await?, json!({ "m.server_notice": {} }));

	client.act(&room, "join").await?;
	client.act(&room, "leave").await
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn registered<'a>(
	&'a self,
	localpart: &str,
	token: &'a str,
) -> Result<(OwnedUserId, Client<'a>)> {
	let user_id = register(self.services, localpart, token).await?;

	Ok((user_id, self.client(token)))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn unreadable_tags(site: Site<'_>) -> Result {
	let (bob, client) = site
		.registered("bob", "notice-room-bob-access-token-000000000")
		.await?;

	let room = site.notify(&bob).await?;
	let path = format!("user/{bob}/rooms/{room}/account_data/m.tag");
	let unreadable = json!({ "tags": "none" });

	client.put(&path, &unreadable).await?;
	site.notify_in(&bob, &room).await?;
	assert_eq!(client.get(&path).await?, unreadable, "the user's tags were replaced");

	cannot_reject(&client, &room).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn another_user(site: Site<'_>) -> Result {
	let (carol, _) = site
		.registered("carol", "notice-room-carol-access-token-0000000")
		.await?;

	let (dave, client) = site
		.registered("dave", "notice-room-dave-access-token-00000000")
		.await?;

	let room = site.notify(&carol).await?;

	site.client(SERVER_TOKEN)
		.act_on(&room, "invite", &dave)
		.await?;

	tag(&client, &dave, &room).await?;

	assert_ne!(site.notify(&dave).await?, room, "a notice in another user's room");
	client.act(&room, "leave").await?;

	site.notify_in(&carol, &room).await
}

// A room whose creation event names no one, as in earlier releases.
#[tracing::instrument(level = "debug", skip_all)]
async fn tagged_by_hand(site: Site<'_>) -> Result {
	let (erin, client) = site
		.registered("erin", "notice-room-erin-access-token-00000000")
		.await?;

	let room = site
		.client(SERVER_TOKEN)
		.create_room(&json!({ "invite": [erin] }))
		.await?;

	tag(&client, &erin, &room).await?;
	cannot_reject(&client, &room).await?;

	site.notify_in(&erin, &room).await
}

/// Two first notices share the room and its invite.
///
/// Both wait on the recipient's lock. Once it is released, the first sends the
/// invite before the second finds the room.
#[tracing::instrument(level = "debug", skip_all)]
async fn first_notices_together(site: Site<'_>) -> Result {
	let (frank, _) = site
		.registered("frank", "notice-room-frank-access-token-0000000")
		.await?;

	let held = site.services.admin.lock_notices(&frank).await;
	let notices = pin!(join(site.notify(&frank), site.notify(&frank)));
	let Some(notices) = waiting(notices).await else {
		return Err!("the notices did not wait for the one before them");
	};

	let before = site.invited(&frank).await;

	drop(held);

	let (first, second) = notices.await;
	let room = first?;

	assert_eq!(second?, room, "two notice rooms");
	assert!(before.is_empty(), "a room was made meanwhile");
	assert_eq!(site.invited(&frank).await, from_ref(&room));

	let path = room_path(&room, "messages?dir=b&limit=50");
	let messages = site.client(SERVER_TOKEN).get(&path).await?;
	let invites = messages["chunk"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(|event| event["type"] == "m.room.member" && event["state_key"] == frank.as_str())
		.count();

	assert_eq!(invites, 1, "{messages}");

	Ok(())
}

/// Sends the user a notice and returns the room it went to.
///
/// The response names only the event, so the room is read from that.
#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn notify(&self, user_id: &UserId) -> Result<OwnedRoomId> {
	let body = json!({
		"user_id": user_id,
		"content": { "msgtype": "m.text", "body": "notice" },
	});

	let response = self
		.client(ADMIN_TOKEN)
		.admin_api(Method::POST, "v1/send_server_notice", &body, 200)
		.await?;

	let response: Value = from_str(&response)?;
	let event_id = EventId::parse(field(&response, "event_id")?)?;

	self.services
		.timeline
		.get_pdu(&event_id)
		.await
		.map(|pdu| pdu.room_id)
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn notify_in(&self, user_id: &UserId, room_id: &RoomId) -> Result {
	assert_eq!(self.notify(user_id).await?, room_id, "a second notice room");

	Ok(())
}

#[implement(Site, params = "<'_>")]
fn client<'a>(&'a self, token: &'a str) -> Client<'a> {
	Client {
		services: self.services,
		base: self.base,
		token,
	}
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn invited(&self, user_id: &UserId) -> Vec<OwnedRoomId> {
	self.services
		.state_cache
		.rooms_invited(user_id)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn tags(client: &Client<'_>, user_id: &UserId, room_id: &RoomId) -> Result<Value> {
	client
		.get(&tags_path(user_id, room_id))
		.await
		.map(|response| response["tags"].clone())
}

fn tags_path(user_id: &UserId, room_id: &RoomId) -> String {
	format!("user/{user_id}/rooms/{room_id}/tags")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn cannot_reject(client: &Client<'_>, room_id: &RoomId) -> Result {
	let leave = client.url(&room_path(room_id, "leave"));
	let response = client.post_url(&leave, &json!({})).await?;

	refused(response, StatusCode::FORBIDDEN, "M_CANNOT_LEAVE_SERVER_NOTICE_ROOM")
		.await
		.map(drop)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn tag(client: &Client<'_>, user_id: &UserId, room_id: &RoomId) -> Result {
	let path = format!("{}/m.server_notice", tags_path(user_id, room_id));

	client.put(&path, &json!({})).await.map(drop)
}
