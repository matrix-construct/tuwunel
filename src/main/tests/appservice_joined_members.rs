#![cfg(test)]

use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result, err,
	ruma::{OwnedUserId, RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::{Client, field, register},
	fixture::boot,
	membership::room_path,
	refused::refused,
};

mod appservice;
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

/// The accounts every case needs.
///
/// The reply to the bot's registration also holds its token and its device.
struct Participants {
	owner_id: OwnedUserId,
	bot_id: OwnedUserId,
	registered: Value,
}

const OWNER_TOKEN: &str = "appservice-joined-members-owner-token";
const OUTSIDER_TOKEN: &str = "appservice-joined-members-outsider-token";
const BRIDGE_TOKEN: &str = "appservice-joined-members-bridge-token";

const BRIDGE: Bridge<'static> = Bridge {
	id: "appservice-joined-members",
	token: BRIDGE_TOKEN,
	sender_localpart: "members_bridge",
	users: Some("^@members_bot:.*$"),
	aliases: None,
};

/// An appservice lists a room's joined members through one of its users.
///
/// Its own sender user never joins the room. The request on the appservice
/// token is refused while none of its namespaced users is joined, served once
/// one is, and refused again after that user leaves. An ordinary user outside
/// the room stays refused.
#[test]
fn appservice_lists_joined_members_through_its_user() -> Result {
	boot_quietly("appservice-joined-members", exercise)
}

/// An appservice acts as a device of its user only where the user has it.
#[test]
fn appservice_names_its_users_device() -> Result {
	boot_quietly("appservice-user-device", device)
}

fn boot_quietly<Exercise>(name: &str, exercise: Exercise) -> Result
where
	Exercise: AsyncFnOnce(&Services, &str) -> Result,
{
	let options = ["logging.enable=false", "registration.grant_admin_to_first_user=false"];

	boot(name, options, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let bridge = Client { services, base, token: BRIDGE_TOKEN };
	let Participants { owner_id, bot_id, registered } = register_all(&bridge).await?;
	let bot_token = field(&registered, "access_token")?;
	let bot = Client { services, base, token: bot_token };
	let owner = Client { services, base, token: OWNER_TOKEN };
	let outsider = Client { services, base, token: OUTSIDER_TOKEN };

	let room_id = owner
		.create_room(&json!({ "preset": "private_chat", "invite": [&bot_id] }))
		.await?;

	// The bot is only invited, so the appservice has no user in the room yet.
	forbidden(&bridge, &room_id).await?;

	bot.act(&room_id, "join").await?;

	let members = bridge
		.get(&room_path(&room_id, "joined_members"))
		.await?;

	let joined = members
		.get("joined")
		.and_then(Value::as_object)
		.ok_or_else(|| err!("the reply carries no `joined` object: {members}"))?;

	assert!(joined.contains_key(owner_id.as_str()), "the owner is missing: {members}");
	assert!(joined.contains_key(bot_id.as_str()), "the bot is missing: {members}");
	assert_eq!(joined.len(), 2, "unexpected members: {members}");

	forbidden(&outsider, &room_id).await?;
	bot.act(&room_id, "leave").await?;
	forbidden(&bridge, &room_id).await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register_all(bridge: &Client<'_>) -> Result<Participants> {
	let owner_id = register(bridge.services, "members_owner", OWNER_TOKEN).await?;

	register(bridge.services, "members_outsider", OUTSIDER_TOKEN).await?;
	register_appservice(bridge.services, &BRIDGE).await?;

	let bot = json!({ "type": "m.login.application_service", "username": "members_bot" });
	let registered = bridge.post("register", &bot).await?;
	let bot_id = field(&registered, "user_id")?.try_into()?;

	Ok(Participants { owner_id, bot_id, registered })
}

async fn device(services: &Services, base: &str) -> Result {
	let bridge = Client { services, base, token: BRIDGE_TOKEN };
	let Participants { bot_id, registered, .. } = register_all(&bridge).await?;

	let device_id = field(&registered, "device_id")?;

	names_an_unknown_device(&bridge, &bot_id, device_id).await
}

/// A device its user does not have is refused with `M_UNKNOWN_DEVICE`.
///
/// That holds under both names of the parameter, and under each a device the
/// user does have is accepted.
#[tracing::instrument(level = "debug", skip_all)]
async fn names_an_unknown_device(bridge: &Client<'_>, bot_id: &UserId, known: &str) -> Result {
	for name in ["device_id", "org.matrix.msc3202.device_id"] {
		let url =
			|device| bridge.url(&format!("account/whoami?user_id={bot_id}&{name}={device}"));
		let unknown = bridge.get_url(&url("NOSUCHDEVICE")).await?;

		refused(unknown, StatusCode::BAD_REQUEST, "M_UNKNOWN_DEVICE").await?;

		let named = bridge.get_url(&url(known)).await?;

		answered(named, StatusCode::OK).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn forbidden(client: &Client<'_>, room_id: &RoomId) -> Result {
	let response = joined_members(client, room_id).await?;

	answered(response, StatusCode::FORBIDDEN)
		.await
		.map(drop)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn joined_members(client: &Client<'_>, room_id: &RoomId) -> Result<Response> {
	let url = client.url(&room_path(room_id, "joined_members"));

	client.get_url(&url).await
}
