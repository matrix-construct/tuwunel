#![cfg(test)]

use reqwest::Method;
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_database::Json;
use tuwunel_service::Services;

use self::{
	client::{Client, accepted, register},
	fixture::boot,
};

#[expect(dead_code)] // Every request here names its method.
mod client;
mod fixture;

const ACCESS_TOKEN: &str = "device-last-seen-test-access-token";
const OTHER: &str = "OTHER";
const UNSEEN: &str = "UNSEEN";

/// Renaming a device tells nothing about when and where it was last seen,
/// unless the device renames itself.
///
/// What a device lacks is left out of the answers, never sent as null.
#[test]
fn a_rename_moves_only_the_renamers_last_seen_data() -> Result {
	let options = ["presence.allow_local=false", "presence.allow_outgoing=false"];

	boot("device-last-seen", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "alice", ACCESS_TOKEN).await?;
	let client = Client { services, base, token: ACCESS_TOKEN };
	let (_, own, _) = services
		.users
		.find_from_access_token(ACCESS_TOKEN)
		.await?;

	let own = own.as_str();
	let nulls = json!({"device_id": UNSEEN, "display_name": null,
		"last_seen_ip": null, "last_seen_ts": null});

	for device_id in [own, OTHER] {
		store(services, &user_id, device_id, &seen(device_id, "first"));
	}

	store(services, &user_id, UNSEEN, &nulls);

	assert_eq!(get(&client, UNSEEN).await?, json!({"device_id": UNSEEN}), "unset fields");

	let listed = request(&client, Method::GET, "devices", &json!({})).await?;
	let unseen = listed["devices"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|device| device["device_id"] == UNSEEN);

	assert_eq!(unseen, Some(&json!({"device_id": UNSEEN})), "unset fields in the list");

	for device_id in [own, OTHER, UNSEEN] {
		let path = format!("devices/{device_id}");

		request(&client, Method::PUT, &path, &json!({"display_name": "renamed"})).await?;
	}

	let renamed = json!({"device_id": UNSEEN, "display_name": "renamed"});

	assert_eq!(get(&client, UNSEEN).await?, renamed, "a device never seen");

	let renamed = seen(OTHER, "renamed");

	assert_eq!(get(&client, OTHER).await?, renamed, "a device renamed by another");

	let itself = get(&client, own).await?;

	assert_eq!(itself["display_name"], "renamed", "{itself}");
	assert_eq!(itself["last_seen_ip"], "127.0.0.1", "a device renamed by itself: {itself}");
	assert!(
		itself["last_seen_ts"].as_u64() > Some(1),
		"a device renamed by itself: {itself}"
	);

	Ok(())
}

fn store(services: &Services, user_id: &UserId, device_id: &str, device: &Value) {
	services.db["userdeviceid_metadata"].put((user_id, device_id), Json(device));
}

fn seen(device_id: &str, name: &str) -> Value {
	json!({"device_id": device_id, "display_name": name,
		"last_seen_ip": "192.0.2.1", "last_seen_ts": 1})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn get(client: &Client<'_>, device_id: &str) -> Result<Value> {
	request(client, Method::GET, &format!("devices/{device_id}"), &json!({})).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn request(client: &Client<'_>, method: Method, path: &str, body: &Value) -> Result<Value> {
	let response = client
		.request(method, &client.url(path), body)
		.await?;

	accepted(response).await
}
