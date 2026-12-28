//! A server admin redacts the events of this server's users in any room they
//! are in, without the power to redact others' events there.
//!
//! Any other member needs that power. A server ACL stays closed to a request
//! from the admin too, since redacting it shuts every server out.

#![cfg(test)]

use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{EventId, OwnedEventId, RoomId},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	client::{Client, field, register},
	fixture::boot,
	membership::room_path,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/get.rs"]
mod get;

#[path = "client/membership.rs"]
#[expect(
	dead_code,
	reason = "Only the self-action and the room path are used."
)]
mod membership;

#[path = "client/refused.rs"]
mod refused;

const ADMIN: &str = "redact-as-admin-admin-client-access-token";
const AUTHOR: &str = "redact-as-admin-author-client-access-token";
const MEMBER: &str = "redact-as-admin-member-client-access-token";

#[test]
fn an_admin_redacts_a_local_users_message() -> Result {
	boot("redact_as_admin", ["admin.room.create=true"], exercise)
}

/// The author's room gives its other members no power.
///
/// One of them is refused, and the admin's redaction applies. A server ACL is
/// closed to requests from the admin as well.
#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let admin_id = register(services, "admin", ADMIN).await?;
	let client = |token| Client { services, base, token };
	let (admin, author, member) = (client(ADMIN), client(AUTHOR), client(MEMBER));

	register(services, "author", AUTHOR).await?;
	register(services, "member", MEMBER).await?;
	services.admin.make_user_admin(&admin_id).await?;

	let acl = json!({
		"type": "m.room.server_acl",
		"state_key": "",
		"content": { "allow": ["*"] },
	});

	let room = author
		.create_room(&json!({ "preset": "public_chat", "initial_state": [acl] }))
		.await?;

	for joiner in [&admin, &member] {
		joiner.act(&room, "join").await?;
	}

	let message = author.say(&room).await?;

	refused(member.strip(&room, &message).await?, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
	assert_eq!(author.body(&room, &message).await?, "hello", "the refused redaction applied");

	answered(admin.strip(&room, &message).await?, StatusCode::OK).await?;
	assert_eq!(author.body(&room, &message).await?, Value::Null, "the message is whole");

	let state = author.get(&room_path(&room, "state")).await?;
	let acl_id = state
		.as_array()
		.into_iter()
		.flatten()
		.find(|event| event["type"] == "m.room.server_acl")
		.map(|event| field(event, "event_id"))
		.expect("the room has an ACL")?;

	let reply = admin.strip(&room, acl_id.try_into()?).await?;

	refused(reply, StatusCode::FORBIDDEN, "M_FORBIDDEN")
		.await
		.map(drop)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn say(&self, room: &RoomId) -> Result<OwnedEventId> {
	let url = self.url(&room_path(room, "send/m.room.message/said"));
	let content = json!({ "msgtype": "m.text", "body": "hello" });
	let reply = self.request(Method::PUT, &url, &content).await?;
	let reply: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

	let event_id = field(&reply, "event_id")?.try_into()?;

	Ok(event_id)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn strip(&self, room: &RoomId, event_id: &EventId) -> Result<Response> {
	let url = self.url(&room_path(room, &format!("redact/{event_id}/strip")));

	self.request(Method::PUT, &url, &json!({})).await
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn body(&self, room: &RoomId, event_id: &EventId) -> Result<Value> {
	let event = self
		.get(&room_path(room, &format!("event/{event_id}")))
		.await?;

	let body = event["content"]["body"].clone();

	Ok(body)
}
