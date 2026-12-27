#![cfg(test)]

use reqwest::{Response, StatusCode};
use serde_json::{Value, from_str, json};
use tuwunel_core::{
	Result, err,
	ruma::{DeviceId, OwnedUserId, RoomId, UserId},
};
use tuwunel_service::{
	Services,
	users::{NewDevice, Register},
};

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
const GUEST_TOKEN: &str = "appservice-joined-members-guest-token";

const BRIDGE: Bridge<'static> = Bridge {
	id: "appservice-joined-members",
	token: BRIDGE_TOKEN,
	sender_localpart: "members_bridge",
	users: Some("^@members_(bot|unborn):.*$"),
	aliases: None,
};

/// An appservice lists a room's joined members through one of its users.
///
/// Its own sender user never joins the room. The request on the appservice
/// token is refused while none of its namespaced users is joined, served once
/// one is, and refused again after that user leaves. An ordinary user outside
/// the room stays refused. The bot has no avatar, so its entry has no field for
/// one.
#[test]
fn appservice_lists_joined_members_through_its_user() -> Result {
	boot_quietly("appservice-joined-members", exercise)
}

/// An appservice acts as its user on the routes that serve a request without a
/// token too.
///
/// Those are the room summary and the version list. The refusals are the ones
/// its requests get elsewhere: a user outside its namespace, a device the user
/// does not have, a locked user. Account management takes no appservice token.
#[test]
fn appservice_acts_as_its_user_where_a_token_is_optional() -> Result {
	boot_quietly("appservice-optional-token", optional)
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
	assert_eq!(joined[bot_id.as_str()].get("avatar_url"), None, "no avatar: {members}");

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

async fn optional(services: &Services, base: &str) -> Result {
	let bridge = Client { services, base, token: BRIDGE_TOKEN };
	let Participants { owner_id, bot_id, registered } = register_all(&bridge).await?;

	register_guest(services).await?;

	let device_id = field(&registered, "device_id")?;

	names_an_unknown_device(&bridge, &bot_id, device_id).await?;
	summarizes_as_its_user(&bridge, &bot_id).await?;
	lists_versions_as_its_user(&bridge, &bot_id, &owner_id).await?;
	leaves_accounts_alone(&bridge, &bot_id, device_id.into()).await
}

/// Register an account without a password and give it a device.
///
/// That is what a guest registration makes.
#[tracing::instrument(level = "debug", skip_all)]
async fn register_guest(services: &Services) -> Result {
	let guest_id =
		UserId::parse_with_server_name("members_guest", services.globals.server_name())?;
	let account = Register {
		user_id: Some(&guest_id),
		..Default::default()
	};

	let device = NewDevice {
		access_token: Some(GUEST_TOKEN),
		..Default::default()
	};

	services.users.full_register(account).await?;
	services
		.users
		.create_device(&guest_id, device)
		.await
		.map(drop)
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

/// The summary of a private room is for its members, one of them a user of the
/// appservice.
///
/// Its guest access is open, as the preset has it, which shows the room to
/// neither a guest nor the appservice's own user, whose account has no password
/// either.
#[tracing::instrument(level = "debug", skip_all)]
async fn summarizes_as_its_user(bridge: &Client<'_>, bot_id: &UserId) -> Result {
	let owner = Client { token: OWNER_TOKEN, ..*bridge };
	let guest = Client { token: GUEST_TOKEN, ..*bridge };
	let private = owner
		.create_room(&json!({ "preset": "private_chat", "invite": [bot_id] }))
		.await?;

	let public = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let join = bridge.url(&format!("{}?user_id={bot_id}", room_path(&private, "join")));
	let joined = bridge.post_url(&join, &json!({})).await?;

	answered(joined, StatusCode::OK).await?;

	let member = summary(bridge, &private, &format!("?user_id={bot_id}")).await?;
	let member: Value = from_str(&answered(member, StatusCode::OK).await?)?;

	assert_eq!(member["membership"], "join", "{member}");

	for client in [bridge, &guest] {
		let hidden = summary(client, &private, "").await?;

		refused(hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;

		let shown = summary(client, &public, "").await?;

		answered(shown, StatusCode::OK).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn summary(client: &Client<'_>, room_id: &RoomId, query: &str) -> Result<Response> {
	let url = client.client_url("v1/", &format!("room_summary/{room_id}{query}"));

	client.get_url(&url).await
}

/// Bridges ask for the version list as their own user when they start.
///
/// The user need not be registered yet. A lock ends the answers and its removal
/// brings them back.
#[tracing::instrument(level = "debug", skip_all)]
async fn lists_versions_as_its_user(
	bridge: &Client<'_>,
	bot_id: &UserId,
	owner_id: &UserId,
) -> Result {
	let unborn = UserId::parse_with_server_name("members_unborn", bot_id.server_name())?;
	let versions = async |user_id: &UserId| {
		let url = bridge.client_url("versions", &format!("?user_id={user_id}"));

		bridge.get_url(&url).await
	};

	let users = &bridge.services.users;
	let sender = bridge
		.get_url(&bridge.client_url("versions", ""))
		.await?;

	answered(sender, StatusCode::OK).await?;
	answered(versions(bot_id).await?, StatusCode::OK).await?;
	answered(versions(&unborn).await?, StatusCode::OK).await?;
	refused(versions(owner_id).await?, StatusCode::BAD_REQUEST, "M_EXCLUSIVE").await?;

	users.set_locked(bot_id, owner_id);
	refused(versions(bot_id).await?, StatusCode::UNAUTHORIZED, "M_USER_LOCKED").await?;

	users.clear_locked(bot_id);
	answered(versions(bot_id).await?, StatusCode::OK)
		.await
		.map(drop)
}

/// An appservice may neither change its user's password nor deactivate it.
///
/// Both routes answer as they do without a token and leave the account as it
/// was.
#[tracing::instrument(level = "debug", skip_all)]
async fn leaves_accounts_alone(
	bridge: &Client<'_>,
	bot_id: &UserId,
	device_id: &DeviceId,
) -> Result {
	let users = &bridge.services.users;
	let password = json!({ "new_password": "chosen-by-the-bridge" });
	let nothing = json!({});

	for (path, body) in [("account/password", &password), ("account/deactivate", &nothing)] {
		let url = bridge.url(&format!("{path}?user_id={bot_id}"));
		let reply = bridge.post_url(&url, body).await?;

		refused(reply, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN").await?;
	}

	assert!(!users.has_password(bot_id).await?, "the bridge gave {bot_id} a password");
	assert!(users.device_exists(bot_id, device_id).await, "the bridge deactivated {bot_id}");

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
