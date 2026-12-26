#![cfg(test)]

use reqwest::{Response, StatusCode};
use serde_json::{Map, Value, json};
use tuwunel_core::{
	Result,
	ruma::{
		DeviceId, UserId, device_id,
		serde::{Base64, base64::Standard},
	},
};
use tuwunel_database::Json;
use tuwunel_service::{Services, users::NewDevice};

use self::{
	client::{Client, PASSWORD, register_account},
	fixture::boot,
};

#[expect(
	dead_code,
	reason = "the shared client harness exposes helpers used by sibling integration tests"
)]
mod client;
mod fixture;

const ACCESS_TOKEN: &str = "device-key-read-errors-test-access-token";
const DEVICE: &str = "READERRORS";

/// Device-key replacement must distinguish an absent row from an unreadable
/// one.
///
/// The same keys sent again must keep the signatures they gained.
#[test]
fn device_key_read_errors_preserve_stored_bytes() -> Result {
	boot("device-key-read-errors", [], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register_account(services, "keyreader", PASSWORD).await?;
	let device_id = device_id!(DEVICE);

	let new_device = NewDevice {
		device_id: Some(device_id),
		access_token: Some(ACCESS_TOKEN),
		..Default::default()
	};

	services
		.users
		.create_device(&user_id, new_device)
		.await?;

	let client = Client { services, base, token: ACCESS_TOKEN };
	let original = device_keys(&user_id, 1, 2, 3);
	let first = upload(&client, &original).await?;
	assert_eq!(first.status(), StatusCode::OK, "first device-key upload");
	assert_eq!(stored_keys(services, &user_id, device_id).await?, original);

	let replacement = device_keys(&user_id, 4, 5, 6);
	let changed = upload(&client, &replacement).await?;
	assert_eq!(changed.status(), StatusCode::OK, "changed device-key upload");
	assert_eq!(stored_keys(services, &user_id, device_id).await?, replacement);

	let replacement = repeated_uploads_merge(&client, &user_id, device_id).await?;

	let malformed = upload(&client, &json!({})).await?;
	assert_eq!(
		malformed.status(),
		StatusCode::BAD_REQUEST,
		"malformed uploaded keys must remain a client error",
	);
	assert_eq!(
		stored_keys(services, &user_id, device_id).await?,
		replacement,
		"a malformed upload must not change the stored keys",
	);

	let keyid_key = &services.db["keyid_key"];
	let candidate = device_keys(&user_id, 8, 9, 10);
	let mut failures = Vec::new();
	for (case, invalid_bytes) in [
		("missing typed fields", b"{}".as_slice()),
		("invalid JSON syntax", b"not-json".as_slice()),
		("truncated JSON", b"{".as_slice()),
		("invalid UTF-8", b"\x80".as_slice()),
	] {
		keyid_key.put_raw((&user_id, device_id), invalid_bytes);

		let response = upload(&client, &candidate).await?;
		let stored = keyid_key.qry(&(&user_id, device_id)).await?;
		let preserved = stored.as_ref() == invalid_bytes;
		if response.status() != StatusCode::INTERNAL_SERVER_ERROR || !preserved {
			failures.push((case, response.status(), preserved));
		}
	}

	assert!(
		failures.is_empty(),
		"corrupt stored keys must return 500 and remain unchanged: {failures:?}",
	);

	Ok(())
}

/// Uploads the device's keys again and again, as nheko does with every batch of
/// one-time keys and without the cross-signing signature they gained.
///
/// The last keys stored are returned.
#[tracing::instrument(level = "debug", skip_all)]
async fn repeated_uploads_merge(
	client: &Client<'_>,
	user_id: &UserId,
	device_id: &DeviceId,
) -> Result<Value> {
	let services = client.services;
	let plain = device_keys(user_id, 4, 5, 6);
	let crossed = signed(&plain, user_id, "SELF", 11);
	let again = device_keys(user_id, 4, 5, 7);
	let third = signed(&again, user_id, "THIRD", 12);
	let all = signed(&signed(&again, user_id, "SELF", 11), user_id, "THIRD", 12);
	let more = edited(&plain, "algorithms", json!(["m.olm.v1.curve25519-aes-sha2"]));
	let acting = |name| edited(&more, "fi.mau.msc4350.impersonator", json!(name));

	services.db["keyid_key"].put((user_id, device_id), Json(&crossed));

	let cases = [
		("the same keys without a gained signature", &plain, &crossed, 0),
		("a new signature by the device", &again, &signed(&again, user_id, "SELF", 11), 1),
		("one more signature", &third, &all, 1),
		("only unsigned data", &edited(&again, "unsigned", json!({"a": 1})), &all, 0),
		("other algorithms", &more, &more, 1),
		("an extra field", &acting("a"), &acting("a"), 1),
		("an extra field's other value", &acting("b"), &acting("b"), 1),
	];

	for (case, uploaded, expected, announced) in cases {
		let before = services
			.users
			.get_devicelist_version(user_id)
			.await?;

		let response = upload(client, uploaded).await?;
		let after = services
			.users
			.get_devicelist_version(user_id)
			.await?;

		assert_eq!(response.status(), StatusCode::OK, "{case}");
		assert_eq!(&stored_keys(services, user_id, device_id).await?, expected, "{case}");
		assert_eq!(after.checked_sub(before), Some(announced), "{case}: announcements");
	}

	Ok(acting("b"))
}

fn signed(keys: &Value, user_id: &UserId, key_id: &str, seed: u8) -> Value {
	let mut keys = keys.clone();

	keys["signatures"][user_id.as_str()][format!("ed25519:{key_id}")] = json!(encoded(seed, 64));
	keys
}

fn edited(keys: &Value, field: &str, value: Value) -> Value {
	let mut keys = keys.clone();

	keys[field] = value;
	keys
}

#[tracing::instrument(level = "debug", skip_all)]
async fn upload(client: &Client<'_>, device_keys: &Value) -> Result<Response> {
	client
		.post_url(&client.url("keys/upload"), &json!({ "device_keys": device_keys }))
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stored_keys(
	services: &Services,
	user_id: &UserId,
	device_id: &DeviceId,
) -> Result<Value> {
	let stored = services
		.users
		.get_device_keys(user_id, device_id)
		.await?;

	Ok(serde_json::from_str(stored.json().get())?)
}

fn device_keys(user_id: &UserId, curve_seed: u8, signing_seed: u8, signature_seed: u8) -> Value {
	let curve_id = format!("curve25519:{DEVICE}");
	let signing_id = format!("ed25519:{DEVICE}");

	let mut keys = Map::new();
	keys.insert(curve_id, Value::String(encoded(curve_seed, 32)));
	keys.insert(signing_id.clone(), Value::String(encoded(signing_seed, 32)));

	let mut user_signatures = Map::new();
	user_signatures.insert(signing_id, Value::String(encoded(signature_seed, 64)));

	let mut signatures = Map::new();
	signatures.insert(user_id.to_string(), Value::Object(user_signatures));

	json!({
		"user_id": user_id,
		"device_id": DEVICE,
		"algorithms": [
			"m.olm.v1.curve25519-aes-sha2",
			"m.megolm.v1.aes-sha2",
		],
		"keys": keys,
		"signatures": signatures,
	})
}

fn encoded(seed: u8, len: usize) -> String { Base64::<Standard>::new(vec![seed; len]).encode() }
