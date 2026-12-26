#![cfg(test)]

#[expect(
	dead_code,
	reason = "Rooms and plain POST requests are not needed."
)]
mod client;
mod fixture;

mod appservice;

#[path = "client/answered.rs"]
mod answered;

#[path = "fixture/config.rs"]
mod config;

#[path = "client/get.rs"]
mod get;

#[path = "client/guest.rs"]
mod guest;

#[path = "client/refused.rs"]
mod refused;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Config, Result, ruma::UserId};
use tuwunel_service::Services;

use self::{
	appservice::{Bridge, register_appservice},
	client::{Client, register},
	config::amend,
	fixture::boot,
	guest::register_guest,
	refused::refused,
};

const BRIDGE: Bridge<'static> = Bridge {
	id: "suspended-capabilities",
	token: "suspended-capabilities-bridge-token-",
	sender_localpart: "suspended_bridge",
	users: Some("^@suspended_user:.*$"),
	aliases: None,
};

const USER: &str = "suspended-capabilities-user-token-00";
const ADMIN: &str = "suspended-capabilities-admin-token-0";

/// The capabilities a suspended account loses.
///
/// The arrays of answers below follow this order.
const NAMES: [&str; 4] =
	["m.set_displayname", "m.set_avatar_url", "m.3pid_changes", "m.profile_fields"];

/// A suspended account is told that it cannot change its profile or addresses.
///
/// Mail is configured, or `m.3pid_changes` would be off for everyone.
#[test]
fn suspended_capabilities() -> Result {
	let mail = [
		"well_known.client=\"https://localhost\"",
		"smtp.connection_uri=\"smtp://127.0.0.1:1\"",
		"smtp.sender=\"server@localhost\"",
	];

	let options = [
		"logging.enable=false",
		"registration.enable=true",
		"registration.token=\"suspended-capabilities-token\"",
		"registration.guests.enable=true",
	]
	.into_iter()
	.chain(
		mail.into_iter()
			.filter(|_| cfg!(feature = "email")),
	);

	boot("suspended-capabilities", options, async |services, base| {
		let user_id = register(services, "suspended_user", USER).await?;
		let admin_id = register(services, "suspended_admin", ADMIN).await?;

		services.admin.make_user_admin(&admin_id).await?;

		follows_the_suspension(&Client { services, base, token: USER }, &user_id).await?;
		follows_the_suspension(&Client { services, base, token: ADMIN }, &admin_id).await?;
		bridge_is_told_the_same(services, base, &user_id).await?;
		guest_with_nothing_to_change(services, base).await
	})
}

/// The answers turn with the suspension, and the endpoints refuse with them.
///
/// An administrator is exempt from the profile options but not from this.
#[tracing::instrument(level = "debug", skip_all)]
async fn follows_the_suspension(client: &Client<'_>, user_id: &UserId) -> Result {
	let mail = cfg!(feature = "email");
	let open = [true, true, mail, true].map(|enabled| json!({ "enabled": enabled }));
	let closed = [(); 4].map(|()| json!({ "enabled": false }));
	let users = &client.services.users;

	assert_eq!(told(client).await?, open, "{user_id} before the suspension");

	users.set_suspended(user_id, user_id);

	assert_eq!(told(client).await?, closed, "{user_id} while suspended");

	refuses(client, user_id).await?;
	users.clear_suspended(user_id);

	assert_eq!(told(client).await?, open, "{user_id} after the suspension");

	Ok(())
}

/// A bridge is told what holds for the user it acts as.
///
/// It too is exempt from the profile options alone.
#[tracing::instrument(level = "debug", skip_all)]
async fn bridge_is_told_the_same(services: &Services, base: &str, user_id: &UserId) -> Result {
	register_appservice(services, &BRIDGE).await?;
	services.users.set_suspended(user_id, user_id);

	let bridge = Client { services, base, token: BRIDGE.token };
	let answer = bridge
		.get(&format!("capabilities?user_id={user_id}"))
		.await?;

	for name in NAMES {
		assert_eq!(answer["capabilities"][name], json!({ "enabled": false }), "{name}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn told(client: &Client<'_>) -> Result<[Value; 4]> {
	let answer = client.get("capabilities").await?;

	let capabilities = NAMES.map(|name| answer["capabilities"][name].clone());

	Ok(capabilities)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refuses(client: &Client<'_>, user_id: &UserId) -> Result {
	let field = |name: &str| format!("profile/{user_id}/{name}");
	let address = json!({ "medium": "email", "address": "suspended@example.org" });
	let proof = json!({ "sid": "none", "client_secret": "none" });

	for (method, path, body) in [
		(Method::PUT, field("displayname"), json!({ "displayname": "x" })),
		(Method::PUT, field("avatar_url"), json!({ "avatar_url": "mxc://localhost/x" })),
		(Method::PUT, field("com.example.x"), json!({ "com.example.x": "x" })),
		(Method::POST, "account/3pid/add".to_owned(), proof),
		(Method::POST, "account/3pid/delete".to_owned(), address),
	] {
		let reply = client
			.request(method, &client.url(&path), &body)
			.await?;

		refused(reply, StatusCode::FORBIDDEN, "M_USER_SUSPENDED").await?;
	}

	Ok(())
}

/// A guest may change its display name alone, so closing that leaves nothing.
///
/// An empty list of allowed fields beside `enabled` would contradict it.
#[tracing::instrument(level = "debug", skip_all)]
async fn guest_with_nothing_to_change(services: &Services, base: &str) -> Result {
	let (_, token) = register_guest(services, base).await?;
	let guest = Client { services, base, token: &token };

	amend(services, |mut config: Config| {
		config.profile.enable_set_displayname = false;
		config
	})?;

	let answer = told(&guest).await?;

	assert_eq!(answer[3], json!({ "enabled": false }), "{answer:?}");

	Ok(())
}
