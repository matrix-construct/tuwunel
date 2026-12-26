#![cfg(test)]

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_database::Json;
use tuwunel_service::Services;

use self::{
	client::{Client, field, register},
	fixture::boot,
};

#[expect(dead_code)] // Every request here keeps the raw reply.
mod client;
mod fixture;

const ALICE_TOKEN: &str = "backup-version-rules-alice-access-token";
const BOB_TOKEN: &str = "backup-version-rules-bob-access-token";
const ALGORITHM: &str = "m.megolm_backup.v1.curve25519-aes-sha2";

/// A backup version keeps its algorithm and its number.
///
/// Deletion distinguishes a previously deleted version from one that never
/// existed. The server validates both backup metadata and session keys.
#[test]
fn backup_versions_keep_what_identifies_them() -> Result {
	boot("backup-version-rules", [], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let alice = register(services, "alice", ALICE_TOKEN).await?;

	register(services, "bob", BOB_TOKEN).await?;

	let alice_client = Client { services, base, token: ALICE_TOKEN };
	let bob_client = Client { services, base, token: BOB_TOKEN };

	updates_change_only_the_auth_data(&alice_client, &alice).await?;
	deletions_know_what_existed(&alice_client, &bob_client, &alice).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn updates_change_only_the_auth_data(client: &Client<'_>, user_id: &UserId) -> Result {
	let version = create(client).await?;
	let path = format!("room_keys/version/{version}");
	let number: u64 = version.parse()?;
	let (_, before) = call(client, Method::GET, &path, &json!({})).await?;
	let refused = [
		(
			"another algorithm",
			"M_INVALID_PARAM",
			json!({"algorithm": "m.other", "auth_data": {"public_key": "x"}}),
		),
		("another version", "M_INVALID_PARAM", with_version(json!("other"))),
		("a number", "M_INVALID_PARAM", with_version(json!(number))),
		("no object", "M_BAD_JSON", json!({"algorithm": ALGORITHM, "auth_data": "x"})),
		("an array", "M_BAD_JSON", json!([ALGORITHM, {}])),
		("no name", "M_BAD_JSON", json!({"algorithm": 1, "auth_data": {}})),
	];

	for (case, code, body) in refused {
		let (status, answer, after) = update_and_read(client, &path, &body).await?;

		assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {answer}");
		assert_eq!(answer["errcode"], code, "{case}: {answer}");
		assert_eq!(after, before, "{case} changed the backup");
	}

	let accepted = [
		("the same version", with_version(json!(version))),
		("a null version", with_version(json!(null))),
		("no version", metadata("absent")),
	];

	for (case, body) in accepted {
		let (status, answer, after) = update_and_read(client, &path, &body).await?;

		assert_eq!(status, StatusCode::OK, "{case}: {answer}");
		assert_eq!(after["auth_data"], body["auth_data"], "{case} was not stored");
	}

	let keys = format!("room_keys/keys/!room:localhost/session?version={version}");
	let key = json!({"first_message_index": 0, "forwarded_count": 0, "is_verified": false,
		"session_data": {"any": "form"}});

	for field in ["first_message_index", "forwarded_count", "is_verified", "session_data"] {
		let mut key = key.clone();

		key[field] = json!("wrong");

		let (status, answer) = call(client, Method::PUT, &keys, &key).await?;

		assert_eq!(status, StatusCode::BAD_REQUEST, "a first key's {field}: {answer}");
		assert_eq!(answer["errcode"], "M_BAD_JSON", "a first key's {field}: {answer}");
	}

	let rooms = format!("room_keys/keys?version={version}");
	let room = json!({"sessions": {"session": [0, 0, false, {}]}});
	let batch = json!({"rooms": {"!room:localhost": room}});
	let (status, answer) = call(client, Method::PUT, &rooms, &batch).await?;

	assert_eq!(status, StatusCode::BAD_REQUEST, "a key as an array: {answer}");

	let (status, answer) = call(client, Method::PUT, &keys, &key).await?;

	assert_eq!(status, StatusCode::OK, "a first key: {answer}");

	let other = json!({"algorithm": "m.other", "auth_data": {}});
	let missing = call(client, Method::PUT, "room_keys/version/99999", &other).await?;

	assert_not_found("an update of a version that never existed", &missing);

	client.services.db["backupid_algorithm"].put((user_id, &version), Json(json!({})));

	let (status, answer) = call(client, Method::PUT, &path, &metadata("repaired")).await?;

	assert_eq!(status, StatusCode::OK, "damaged metadata could not be repaired: {answer}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn deletions_know_what_existed(
	alice: &Client<'_>,
	bob: &Client<'_>,
	alice_id: &UserId,
) -> Result {
	let theirs = create(bob).await?;
	let theirs = format!("room_keys/version/{theirs}");

	for path in ["room_keys/version/99999", "room_keys/version/abc", &theirs] {
		let answer = call(alice, Method::DELETE, path, &json!({})).await?;

		assert_not_found(path, &answer);
	}

	let (status, answer) = call(bob, Method::GET, &theirs, &json!({})).await?;

	assert_eq!(status, StatusCode::OK, "another user's backup was deleted: {answer}");

	// Alice's earlier version stays the latest once this one is deleted, so it goes too.
	let (_, earlier) = call(alice, Method::GET, "room_keys/version", &json!({})).await?;
	let earlier = format!("room_keys/version/{}", field(&earlier, "version")?);
	let version = create(alice).await?;
	let path = format!("room_keys/version/{version}");
	let key = (alice_id, &version, "!room:localhost", "session");
	let keys = &alice.services.db["backupkeyid_backup"];

	delete(alice, &earlier).await?;
	delete(alice, &path).await?;

	// As a deletion cut short leaves them, for the next one to remove.
	keys.put_raw(key, b"{}");
	delete(alice, &path).await?;

	assert!(!keys.contains(&key).await, "a repeated deletion left keys behind");

	let keys_path = format!("room_keys/keys?version={version}");
	let gone = [
		(Method::GET, path.as_str()),
		(Method::GET, "room_keys/version"),
		(Method::PUT, path.as_str()),
		(Method::DELETE, keys_path.as_str()),
	];

	for (method, path) in gone {
		let case = format!("{method} {path}");
		let answer = call(alice, method, path, &metadata("late")).await?;

		assert_not_found(&case, &answer);
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn create(client: &Client<'_>) -> Result<String> {
	let created = client
		.post("room_keys/version", &metadata("first"))
		.await?;

	field(&created, "version").map(ToOwned::to_owned)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn update_and_read(
	client: &Client<'_>,
	path: &str,
	body: &Value,
) -> Result<(StatusCode, Value, Value)> {
	let (status, answer) = call(client, Method::PUT, path, body).await?;
	let (_, metadata) = call(client, Method::GET, path, &json!({})).await?;

	Ok((status, answer, metadata))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn delete(client: &Client<'_>, path: &str) -> Result {
	let (status, answer) = call(client, Method::DELETE, path, &json!({})).await?;

	assert_eq!(status, StatusCode::OK, "{path}: {answer}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn call(
	client: &Client<'_>,
	method: Method,
	path: &str,
	body: &Value,
) -> Result<(StatusCode, Value)> {
	let response = client
		.request(method, &client.url(path), body)
		.await?;

	let status = response.status();
	let answer = response.json().await?;

	Ok((status, answer))
}

fn with_version(version: Value) -> Value {
	let auth_data = version.to_string();
	let mut metadata = metadata(&auth_data);

	metadata["version"] = version;
	metadata
}

fn metadata(auth_data: &str) -> Value {
	json!({"algorithm": ALGORITHM, "auth_data": {"public_key": auth_data, "signatures": {}}})
}

fn assert_not_found(case: &str, (status, answer): &(StatusCode, Value)) {
	assert_eq!(*status, StatusCode::NOT_FOUND, "{case}: {answer}");
	assert_eq!(answer["errcode"], "M_NOT_FOUND", "{case}: {answer}");
}
