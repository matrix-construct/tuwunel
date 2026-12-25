#![cfg(test)]
#![cfg(feature = "synapse_admin")]

use reqwest::{Method, StatusCode};
use serde_json::{Value, from_str, json};
use tuwunel_core::{
	Result,
	ruma::{RoomId, UserId},
};
use tuwunel_service::{
	Services,
	users::{NewDevice, Register},
};

use self::{
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::{Client, register},
	fixture::boot,
	membership::room_path,
	refused::refused,
};

mod appservice;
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
const GUEST_TOKEN: &str = "suspended-admin-channel-guest-token";
const BRIDGE_TOKEN: &str = "suspended-admin-channel-bridge-token";
const SUSPENDED: &str = "M_USER_SUSPENDED";

const BRIDGE: Bridge<'static> = Bridge {
	id: "suspended-admin-channel",
	token: BRIDGE_TOKEN,
	sender_localpart: "channelbridge",
	users: Some("^@channelghost:.*$"),
	aliases: None,
};

const STATES: [(&str, &str); 2] = [("lock", "locked"), ("suspend", "suspended")];

const OPTIONS: [&str; 3] = [
	"logging.enable=false",
	"admin.room.create=true",
	"registration.grant_admin_to_first_user=false",
];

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
	boot("suspended-admin-channel", OPTIONS, exercise)
}

/// An administrator locks and suspends accounts of every kind (MSC4323).
///
/// An account without a password counts as one too, whether a guest's or an
/// appservice user's. An unknown or deactivated account is a 404, another
/// administrator's a 403, and an administrator may read the state of their own
/// but not set it. Anyone else gets the same 403 whatever account they name.
#[test]
fn administrators_lock_and_suspend_accounts() -> Result {
	boot("lock-and-suspend", OPTIONS, moderation)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn moderation(services: &Services, base: &str) -> Result {
	let admin_id = register(services, "channeladmin", ADMIN_TOKEN).await?;
	let staff_id = register(services, "channelstaff", STAFF_TOKEN).await?;
	let user_id = register(services, "channeluser", USER_TOKEN).await?;
	let gone_id = register(services, "channelgone", OTHER_TOKEN).await?;
	let server_name = services.globals.server_name();
	let ghost_id = UserId::parse_with_server_name("channelghost", server_name)?;
	let guest_id = UserId::parse_with_server_name("channelguest", server_name)?;
	let nobody_id = UserId::parse_with_server_name("channelnobody", server_name)?;
	let remote_id = UserId::parse("@channelremote:elsewhere.example")?;

	services.admin.make_user_admin(&admin_id).await?;
	services.admin.make_user_admin(&staff_id).await?;
	services
		.deactivate
		.full_deactivate(&gone_id, false)
		.await?;

	register_appservice(services, &BRIDGE).await?;
	register_without_password(services, &ghost_id, None).await?;
	register_without_password(services, &guest_id, Some(GUEST_TOKEN)).await?;

	let client = |token| Client { services, base, token };
	let admin = client(ADMIN_TOKEN);
	let user = client(USER_TOKEN);
	let server_user = &services.globals.server_user;

	for state in STATES {
		for target in [&user_id, &guest_id, &ghost_id] {
			sets_and_clears(&admin, state, target).await?;
		}

		for target in [&gone_id, &nobody_id] {
			refuses_both(&admin, state, target, StatusCode::NOT_FOUND).await?;
		}

		moderates(&admin, state, Method::GET, &remote_id, StatusCode::BAD_REQUEST).await?;

		for target in [&staff_id, server_user] {
			refuses_both(&admin, state, target, StatusCode::FORBIDDEN).await?;
		}

		let own = moderates(&admin, state, Method::GET, &admin_id, StatusCode::OK).await?;

		assert_eq!(own[state.1], false, "{own}");
		moderates(&admin, state, Method::PUT, &admin_id, StatusCode::FORBIDDEN).await?;

		for target in [&guest_id, &nobody_id, &gone_id, &remote_id, &user_id, &admin_id] {
			refuses_both(&user, state, target, StatusCode::FORBIDDEN).await?;
		}
	}

	assert!(!services.users.is_locked(&admin_id).await, "an administrator locked themself");
	assert!(
		!services.users.is_suspended(&admin_id).await,
		"an administrator suspended themself"
	);

	locks_out_an_appservice_user(&admin, &ghost_id).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register_without_password(
	services: &Services,
	user_id: &UserId,
	token: Option<&str>,
) -> Result {
	let account = Register {
		user_id: Some(user_id),
		..Default::default()
	};

	services.users.full_register(account).await?;

	let Some(token) = token else {
		return Ok(());
	};

	let device = NewDevice {
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(user_id, device)
		.await
		.map(drop)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sets_and_clears(
	admin: &Client<'_>,
	state @ (route, field): (&str, &str),
	target: &UserId,
) -> Result {
	let read = async |expected: bool| -> Result {
		let body = moderates(admin, state, Method::GET, target, StatusCode::OK).await?;

		assert_eq!(body[field], expected, "{route} {target}: {body}");

		Ok(())
	};

	read(false).await?;

	for value in [true, false] {
		let url = moderation_url(admin, route, target);
		let set = admin
			.request(Method::PUT, &url, &json!({ field: value }))
			.await?;

		answered(set, StatusCode::OK).await?;
		read(value).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refuses_both(
	client: &Client<'_>,
	state: (&str, &str),
	target: &UserId,
	status: StatusCode,
) -> Result {
	moderates(client, state, Method::GET, target, status).await?;
	moderates(client, state, Method::PUT, target, status)
		.await
		.map(drop)
}

/// Send one request for an account's state and require the status, returning
/// the reply's body.
///
/// The body of a `PUT` would set the state, and a refusal must be JSON with an
/// errcode of its own.
#[tracing::instrument(level = "debug", skip_all)]
async fn moderates(
	client: &Client<'_>,
	(route, field): (&str, &str),
	method: Method,
	target: &UserId,
	status: StatusCode,
) -> Result<Value> {
	let url = moderation_url(client, route, target);
	let response = client
		.request(method, &url, &json!({ field: true }))
		.await?;

	let errcode = match status {
		| StatusCode::FORBIDDEN => "M_FORBIDDEN",
		| StatusCode::NOT_FOUND => "M_NOT_FOUND",
		| StatusCode::BAD_REQUEST => "M_INVALID_PARAM",
		| _ => return Ok(from_str(&answered(response, status).await?)?),
	};

	refused(response, status, errcode).await
}

fn moderation_url(client: &Client<'_>, route: &str, target: &UserId) -> String {
	client.client_url("v1/", &format!("admin/{route}/{target}"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn locks_out_an_appservice_user(admin: &Client<'_>, ghost_id: &UserId) -> Result {
	let bridge = Client { token: BRIDGE_TOKEN, ..*admin };
	let whoami = bridge.url(&format!("account/whoami?user_id={ghost_id}"));
	let lock = moderation_url(admin, "lock", ghost_id);
	let nothing = json!({});
	let acts = async || {
		bridge
			.request(Method::GET, &whoami, &nothing)
			.await
	};
	let set_locked = async |locked: bool| {
		let response = admin
			.request(Method::PUT, &lock, &json!({ "locked": locked }))
			.await?;

		answered(response, StatusCode::OK).await
	};

	set_locked(true).await?;
	refused(acts().await?, StatusCode::UNAUTHORIZED, "M_USER_LOCKED").await?;
	set_locked(false).await?;
	answered(acts().await?, StatusCode::OK)
		.await
		.map(drop)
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
