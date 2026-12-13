#![cfg(test)]
#![cfg(feature = "synapse_admin")]

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	membership::room_path,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/admin_api.rs"]
mod admin_api;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/event.rs"]
mod event;

#[expect(dead_code)] // The add-on's invite-and-join helper is unused here.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "client/put.rs"]
mod put;

#[path = "client/refused.rs"]
mod refused;

const ADMIN_TOKEN: &str = "suspended-admin-channel-admin-token";
const STAFF_TOKEN: &str = "suspended-admin-channel-staff-token";
const USER_TOKEN: &str = "suspended-admin-channel-user-token";
const OTHER_TOKEN: &str = "suspended-admin-channel-other-token";
const SUSPENDED: &str = "M_USER_SUSPENDED";

/// Drives a suspended user's sends through the HTTP router (MSC3823).
///
/// A message passes into an invite-only room the user shares with admins
/// alone, joined there by an admin after the suspension. A state event and a
/// redaction of an admin's event stay refused there. So does a message in a
/// room the user is alone in, a public room, a world-readable room, a room of
/// admins the user is not in, the admin room from a suspended admin, and the
/// first room while a non-admin's invite is pending and once they join. Each transaction ID, or the state endpoint, names its case.
#[test]
fn messages_only_a_room_shared_with_admins() -> Result {
	let options = ["admin.room.create=true", "registration.grant_admin_to_first_user=false"];

	boot("suspended-admin-channel", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let admin_id = register(services, "channeladmin", ADMIN_TOKEN).await?;
	let staff_id = register(services, "channelstaff", STAFF_TOKEN).await?;
	let user_id = register(services, "channeluser", USER_TOKEN).await?;
	let other_id = register(services, "channelother", OTHER_TOKEN).await?;

	services.admin.make_user_admin(&admin_id).await?;
	services.admin.make_user_admin(&staff_id).await?;

	let client = |token| Client { services, base, token };
	let admin = client(ADMIN_TOKEN);
	let staff = client(STAFF_TOKEN);
	let user = client(USER_TOKEN);
	let other = client(OTHER_TOKEN);
	let public = json!({ "preset": "public_chat" });
	let world_readable = json!({
		"preset": "private_chat",
		"initial_state": [{
			"type": "m.room.history_visibility",
			"state_key": "",
			"content": { "history_visibility": "world_readable" },
		}],
	});

	let text = json!({ "msgtype": "m.text", "body": "appeal" });
	let solo = user.create_private_room().await?;
	let admin_join = async |room_id: &RoomId, user_id: &UserId| {
		let path = format!("v1/join/{room_id}");
		let body = json!({ "user_id": user_id });

		admin
			.admin_api(Method::POST, &path, &body, 200)
			.await
	};

	let refused_after_join = async |preset: &Value, endpoint: &str| {
		let room_id = admin.create_room(preset).await?;

		admin_join(&room_id, &user_id).await?;
		suspended(&user, &room_id, endpoint, &text).await
	};

	services.users.set_suspended(&user_id, &admin_id);

	let channel = admin.create_private_room().await?;

	admin_join(&channel, &user_id).await?;
	user.send_text(&channel, "channel", "appeal")
		.await?;

	let reply = admin
		.send_text(&channel, "reply", "noted")
		.await?;

	let redaction = json!({ "redacts": reply });
	let topic = json!({ "topic": "appeal" });

	suspended(&user, &channel, "send/m.room.redaction/redaction", &redaction).await?;
	suspended(&user, &channel, "state/m.room.topic/", &topic).await?;
	suspended(&user, &solo, "send/m.room.message/solo", &text).await?;

	refused_after_join(&public, "send/m.room.message/public").await?;
	refused_after_join(&world_readable, "send/m.room.message/world-readable").await?;

	let outside = admin.create_private_room().await?;

	admin_join(&outside, &staff_id).await?;
	suspended(&user, &outside, "send/m.room.message/outside", &text).await?;

	let admin_room = services.admin.get_admin_room().await?;

	services.users.set_suspended(&staff_id, &admin_id);
	suspended(&staff, &admin_room, "send/m.room.message/admin-room", &text).await?;

	admin
		.act_on(&channel, "invite", &other_id)
		.await?;

	suspended(&user, &channel, "send/m.room.message/pending", &text).await?;

	other.act(&channel, "join").await?;
	suspended(&user, &channel, "send/m.room.message/non-admin", &text).await
}

/// Put one event at a room endpoint as this user and require the suspension's
/// refusal.
///
/// The refusal assertion carries the URL, whose transaction ID or state
/// endpoint names the case.
#[tracing::instrument(level = "debug", skip_all)]
async fn suspended(
	client: &Client<'_>,
	room_id: &RoomId,
	endpoint: &str,
	content: &Value,
) -> Result {
	let url = client.url(&room_path(room_id, endpoint));
	let response = client.request(Method::PUT, &url, content).await?;

	refused(response, StatusCode::FORBIDDEN, SUSPENDED)
		.await
		.map(drop)
}
