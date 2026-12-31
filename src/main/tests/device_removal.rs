#![cfg(test)]

use futures::{StreamExt, future::ready};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Error, Result,
	ruma::{UserId, api::appservice::Registration},
};
use tuwunel_service::{Services, users::NewDevice};

use self::{
	bridge::Bridge,
	client::{Client, register},
	fixture::boot,
};

#[path = "appservice/bridge.rs"]
mod bridge;
#[expect(dead_code)] // These requests need no room.
mod client;
mod fixture;

const ALICE_TOKEN: &str = "device-removal-alice-access-token";

const BRIDGE: Bridge<'_> = Bridge {
	id: "device-removal",
	token: "device-removal-bridge-token",
	sender_localpart: "removal-bridge",
	users: Some("@puppet_.*:localhost"),
	aliases: None,
};

/// Only an appservice that manages devices removes one without authentication.
///
/// Both ways to remove a device ask a user to authenticate first. An appservice
/// without that setting is refused outright, since it names no device of its own
/// to authenticate from.
#[test]
fn only_a_device_manager_removes_without_authentication() -> Result {
	boot("device-removal", [], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let exclusive = true;
	let alice = register(services, "alice", ALICE_TOKEN).await?;
	let client = Client { services, base, token: ALICE_TOKEN };

	removes(&client, &alice, StatusCode::UNAUTHORIZED).await?;

	let puppet = UserId::parse_with_server_name("puppet_carol", services.globals.server_name())?;
	let bridge = Client { services, base, token: BRIDGE.token };

	services.users.create(&puppet, None, None).await?;

	for (device_management, expected) in [(false, StatusCode::FORBIDDEN), (true, StatusCode::OK)]
	{
		let registration = Registration {
			device_management,
			..BRIDGE.registration(exclusive)
		};

		services
			.appservice
			.register_appservice(registration)
			.await?;

		removes(&bridge, &puppet, expected).await?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip(client))]
async fn removes(client: &Client<'_>, user_id: &UserId, expected: StatusCode) -> Result {
	for device_id in ["SINGLE", "LISTED"] {
		let new_device = NewDevice {
			device_id: Some(device_id.into()),
			..Default::default()
		};

		client
			.services
			.users
			.create_device(user_id, new_device)
			.await?;
	}

	let ask = async |method: Method, path: &str, body: Value| {
		let url = format!("{}?user_id={user_id}", client.url(path));

		let response = client.request(method, &url, &body).await?;
		let status = response.status();
		let answer = response.text().await?;

		assert_eq!(status, expected, "{path}: {answer}");

		Ok::<_, Error>(())
	};

	ask(Method::DELETE, "devices/SINGLE", json!({})).await?;
	ask(Method::POST, "delete_devices", json!({ "devices": ["LISTED"] })).await?;

	let left = client
		.services
		.users
		.all_device_ids(user_id)
		.filter(|device_id| ready(["SINGLE", "LISTED"].contains(&device_id.as_str())))
		.count()
		.await;

	let kept = if expected.is_success() { 0 } else { 2 };

	assert_eq!(left, kept, "both devices go together, or neither");

	Ok(())
}
