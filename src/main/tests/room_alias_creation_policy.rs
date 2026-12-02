#![cfg(test)]

use reqwest::{Method, Response};
use serde_json::{Value, json};
use tuwunel_core::{
	Result, err,
	ruma::{RoomAliasId, RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	appservice::{Bridge, register_appservice},
	client::{Client, register},
	fixture::boot,
};

mod appservice;
mod client;
mod fixture;

#[path = "client/membership.rs"]
#[expect(dead_code, reason = "Only the self-action is used.")]
mod membership;

const ADMIN_TOKEN: &str = "room-alias-creation-policy-admin-token";
const USER_TOKEN: &str = "room-alias-creation-policy-user-token";
const BRIDGE_TOKEN: &str = "room-alias-creation-policy-bridge-token";

const BRIDGE: Bridge<'static> = Bridge {
	id: "room-alias-creation-policy",
	token: BRIDGE_TOKEN,
	sender_localpart: "alias_bridge",
	users: "^@alias_bridge:.*$",
	aliases: Some("^#bridge_alias:.*$"),
};

/// With alias creation closed to ordinary users, an admin and an appservice
/// still create aliases, and an admin removes one in a room they never joined.
///
/// A moderator's power over a room's aliases and its directory listing lasts
/// only while they are joined.
#[test]
fn alias_authority_keeps_admin_access_and_requires_membership() -> Result {
	boot("room-alias-creation-policy", ["rooms.allow_alias_creation=false"], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let admin_id = register(services, "alias_policy_admin", ADMIN_TOKEN).await?;
	let user_id = register(services, "alias_policy_user", USER_TOKEN).await?;

	services.admin.make_user_admin(&admin_id).await?;

	let admin = Client { services, base, token: ADMIN_TOKEN };
	let user = Client { services, base, token: USER_TOKEN };
	let room_id = admin
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	let server_name = services.globals.server_name();

	assert_status(create_alias(&user, &format!("ordinary:{server_name}"), &room_id).await?, 403)?;
	assert_status(create_alias(&admin, &format!("admin:{server_name}"), &room_id).await?, 200)?;
	assert_status(create_room_with_alias(&user, "ordinary_room").await?, 403)?;
	assert_status(create_room_with_alias(&admin, "admin_room").await?, 200)?;

	register_appservice(services, &BRIDGE).await?;

	let bridge = Client { services, base, token: BRIDGE_TOKEN };

	assert_status(
		create_alias(&bridge, &format!("bridge_alias:{server_name}"), &room_id).await?,
		200,
	)?;

	removal_by_an_unjoined_admin(services, &admin, &user, &user_id).await?;
	authority_of_a_departed_moderator(services, &admin, &user, &user_id).await
}

/// An admin removes an alias in a room they never joined.
///
/// The alias is the user's, and so is every power in the room, so only the
/// admin exemption allows the removal.
async fn removal_by_an_unjoined_admin(
	services: &Services,
	admin: &Client<'_>,
	user: &Client<'_>,
	user_id: &UserId,
) -> Result {
	let room_id = user
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	let name = format!("unjoined:{}", services.globals.server_name());
	let alias = RoomAliasId::parse(format!("#{name}"))?;

	// The user may not create aliases here, so the record stands in for one
	// made before the policy closed.
	services
		.alias
		.set_alias_by(&alias, &room_id, user_id)?;

	assert_accepted(&delete_alias(admin, &name).await?)
}

/// A moderator acts on the room's alias and directory listing only while joined.
///
/// Their power entry outlasts their membership, so leaving alone refuses them
/// and rejoining restores both.
async fn authority_of_a_departed_moderator(
	services: &Services,
	admin: &Client<'_>,
	user: &Client<'_>,
	user_id: &UserId,
) -> Result {
	let power_levels = json!({
		"users": { user_id.as_str(): 50 },
		"events": { "m.room.canonical_alias": 50, "m.room.history_visibility": 50 },
	});

	let body = json!({ "preset": "public_chat", "power_level_content_override": power_levels });
	let room_id = admin.create_room(&body).await?;
	let name = format!("moderated:{}", services.globals.server_name());
	let alias = RoomAliasId::parse(format!("#{name}"))?;

	user.act(&room_id, "join").await?;
	user.act(&room_id, "leave").await?;
	assert_status(create_alias(admin, &name, &room_id).await?, 200)?;
	assert_forbidden(delete_alias(user, &name).await?).await?;
	assert_forbidden(publish(user, &room_id).await?).await?;

	assert_eq!(
		services.alias.resolve_local_alias(&alias).await?,
		room_id,
		"the refused removal dropped the alias"
	);

	user.act(&room_id, "join").await?;
	assert_accepted(&publish(user, &room_id).await?)?;
	assert_accepted(&delete_alias(user, &name).await?)
}

async fn create_alias(client: &Client<'_>, alias: &str, room_id: &RoomId) -> Result<u16> {
	Ok(client
		.services
		.client
		.clients
		.default
		.put(client.url(&format!("directory/room/%23{alias}")))
		.bearer_auth(client.token)
		.json(&json!({ "room_id": room_id }))
		.send()
		.await?
		.status()
		.as_u16())
}

async fn delete_alias(client: &Client<'_>, alias: &str) -> Result<Response> {
	let url = client.url(&format!("directory/room/%23{alias}"));

	client
		.request(Method::DELETE, &url, &json!({}))
		.await
}

async fn publish(client: &Client<'_>, room_id: &RoomId) -> Result<Response> {
	let url = client.url(&format!("directory/list/room/{room_id}"));

	client
		.request(Method::PUT, &url, &json!({ "visibility": "public" }))
		.await
}

fn assert_accepted(response: &Response) -> Result {
	assert_status(response.status().as_u16(), 200)
}

async fn assert_forbidden(response: Response) -> Result {
	let status = response.status().as_u16();
	let body: Value = response.json().await?;

	assert_status(status, 403)?;
	body["errcode"]
		.eq("M_FORBIDDEN")
		.then_some(())
		.ok_or_else(|| err!("errcode was {}, expected M_FORBIDDEN", body["errcode"]))
}

fn assert_status(status: u16, expected: u16) -> Result {
	(status == expected)
		.then_some(())
		.ok_or_else(|| err!("status was {status}, expected {expected}"))
}

async fn create_room_with_alias(client: &Client<'_>, alias_name: &str) -> Result<u16> {
	Ok(client
		.post_url(&client.url("createRoom"), &json!({ "room_alias_name": alias_name }))
		.await?
		.status()
		.as_u16())
}
