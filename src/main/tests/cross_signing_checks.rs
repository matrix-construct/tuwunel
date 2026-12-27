#![cfg(test)]

use futures::StreamExt;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_database::{Json, serialize_key};
use tuwunel_service::Services;

use self::{
	client::{Client, PASSWORD, register},
	cross_signing::{SigningKey, signing_keys},
	fixture::boot,
};

#[expect(dead_code)] // These uploads need no room.
mod client;
#[path = "fixture/cross_signing.rs"]
mod cross_signing;
mod fixture;

const ALICE_TOKEN: &str = "cross-signing-checks-alice-access-token";
const BOB_TOKEN: &str = "cross-signing-checks-bob-access-token";
const CAROL_TOKEN: &str = "cross-signing-checks-carol-access-token";

/// The self-signing and user-signing keys must be signed by the user's master
/// key, and an upload that no password could make valid asks for none.
///
/// Keys stored before that was checked are still served, and sending them again
/// still succeeds. So does repeating a reset that kept a key and signed it anew.
#[test]
fn cross_signing_keys_are_signed_by_the_root_key() -> Result {
	boot("cross-signing-checks", [], exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let alice = register(services, "alice", ALICE_TOKEN).await?;
	let bob = register(services, "bob", BOB_TOKEN).await?;
	let carol = register(services, "carol", CAROL_TOKEN).await?;

	uploads_are_checked(&Client { services, base, token: ALICE_TOKEN }, &alice).await?;
	stored_keys_stay_valid(&Client { services, base, token: BOB_TOKEN }, &bob).await?;
	a_reset_can_be_repeated(&Client { services, base, token: CAROL_TOKEN }, &carol).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn uploads_are_checked(client: &Client<'_>, user_id: &UserId) -> Result {
	let good = signing_keys(user_id)?;
	let stranger = SigningKey::new()?;
	let unrelated = stranger.sign(user_id, SigningKey::new()?.object(user_id, "self_signing"))?;
	let unsigned = SigningKey::new()?.object(user_id, "user_signing");
	let misnamed = json!({"user_id": user_id, "usage": ["master"],
		"keys": {"ed25519:NAME": stranger.public_key}});

	let refused = [
		(
			"no root key",
			"M_MISSING_PARAM",
			json!({"self_signing_key": good["self_signing_key"]}),
		),
		(
			"no root key",
			"M_MISSING_PARAM",
			json!({"user_signing_key": good["user_signing_key"]}),
		),
		(
			"signed by another key",
			"M_INVALID_SIGNATURE",
			with(&good, "self_signing_key", unrelated),
		),
		("not signed", "M_INVALID_SIGNATURE", with(&good, "user_signing_key", unsigned)),
		("misnamed", "M_INVALID_PARAM", json!({"master_key": misnamed})),
	];

	for (case, code, body) in refused {
		let (status, answer) = upload(client, &body).await?;

		assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {answer}");
		assert_eq!(answer["errcode"], code, "{case}: {answer}");
	}

	assert_eq!(served(client, user_id).await?, json!({}), "a refused upload was stored");

	let before = client.services.globals.current_count();
	let (status, answer) = upload(client, &json!({})).await?;

	assert_eq!(status, StatusCode::OK, "an empty upload: {answer}");
	let announced = client
		.services
		.users
		.keys_changed(user_id, before, None)
		.count()
		.await;

	assert_eq!(announced, 0, "an empty upload was announced");

	let auth = |challenge: &Value| password_auth(user_id, challenge);
	let root = SigningKey::new()?;
	let signed = |usage| root.sign(user_id, SigningKey::new()?.object(user_id, usage));
	let first = json!({"master_key": root.object(user_id, "master"),
		"self_signing_key": signed("self_signing")?});

	let (status, answer) = upload(client, &first).await?;

	assert_eq!(status, StatusCode::OK, "signed keys: {answer}");

	let row = (user_id, root.public_key.as_str());
	let signatures = json!({"@eve:elsewhere.test": {"ed25519:E": "x"}});
	let gained = with(&first["master_key"], "signatures", signatures);

	client.services.db["keyid_key"].put(row, Json(&gained));

	let (status, answer) = upload(client, &first).await?;

	assert_eq!(status, StatusCode::OK, "the same keys once others signed them: {answer}");

	let unsigned = with(&first["self_signing_key"], "signatures", json!({}));
	let unsigned = with(&first, "self_signing_key", unsigned);
	let (status, challenge) = upload(client, &unsigned).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "a key without its signature: {challenge}");

	let (status, answer) = upload(client, &with(&unsigned, "auth", auth(&challenge))).await?;

	assert_eq!(status, StatusCode::BAD_REQUEST, "a key without its signature: {answer}");
	assert_eq!(answer["errcode"], "M_INVALID_SIGNATURE", "{answer}");

	let extended = with(&first["master_key"], "extra", json!("signed"));
	let (status, answer) = upload(client, &json!({"master_key": extended})).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "a changed root key: {answer}");

	let next = json!({"user_signing_key": signed("user_signing")?});
	let (status, challenge) = upload(client, &next).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "a key added later: {challenge}");

	let (status, answer) = upload(client, &with(&next, "auth", auth(&challenge))).await?;

	assert_eq!(status, StatusCode::OK, "a key signed by the stored root key: {answer}");

	let unsigned = with(&next["user_signing_key"], "signatures", json!({}));
	let (status, answer) = upload(client, &json!({"user_signing_key": unsigned})).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "the same key without its signature: {answer}");

	let served = served(client, user_id).await?;

	assert_eq!(served["master_key"]["keys"], first["master_key"]["keys"]);
	assert_eq!(served["self_signing_key"], first["self_signing_key"]);
	assert_eq!(served["user_signing_key"], next["user_signing_key"]);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stored_keys_stay_valid(client: &Client<'_>, user_id: &UserId) -> Result {
	let db = &client.services.db;
	let rows = [
		("master_key", "master", "userid_masterkeyid"),
		("self_signing_key", "self_signing", "userid_selfsigningkeyid"),
		("user_signing_key", "user_signing", "userid_usersigningkeyid"),
	];

	let mut stored = json!({});

	for (name, usage, pointers) in rows {
		let key = SigningKey::new()?;
		let object = key.object(user_id, usage);
		let row = (user_id, key.public_key.as_str());

		db["keyid_key"].put(row, Json(&object));
		db[pointers].insert(user_id, serialize_key(row)?);
		stored[name] = object;
	}

	assert_eq!(served(client, user_id).await?, stored, "unsigned stored keys");

	let (status, answer) = upload(client, &stored).await?;

	assert_eq!(status, StatusCode::OK, "the stored keys sent again: {answer}");

	Ok(())
}

/// A new root key may sign the keys the old one signed.
///
/// The stored keys then carry both signatures, and a client that lost the
/// answer sends only the new ones.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_reset_can_be_repeated(client: &Client<'_>, user_id: &UserId) -> Result {
	let first = signing_keys(user_id)?;
	let (status, answer) = upload(client, &first).await?;

	assert_eq!(status, StatusCode::OK, "new keys: {answer}");

	let root = SigningKey::new()?;
	let kept = |name: &str| root.sign(user_id, first[name].clone());
	let reset = json!({"master_key": root.object(user_id, "master"),
		"self_signing_key": kept("self_signing_key")?,
		"user_signing_key": kept("user_signing_key")?});

	let (status, challenge) = upload(client, &reset).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "a reset: {challenge}");

	let auth = password_auth(user_id, &challenge);
	let (status, answer) = upload(client, &with(&reset, "auth", auth)).await?;

	assert_eq!(status, StatusCode::OK, "a reset: {answer}");

	let (status, answer) = upload(client, &reset).await?;

	assert_eq!(status, StatusCode::OK, "the reset sent again: {answer}");

	for name in ["self_signing_key", "user_signing_key"] {
		let outdated = with(&reset, name, first[name].clone());
		let (status, answer) = upload(client, &outdated).await?;

		assert_eq!(status, StatusCode::UNAUTHORIZED, "{name} by the old root key: {answer}");
	}

	Ok(())
}

fn password_auth(user_id: &UserId, challenge: &Value) -> Value {
	json!({"type": "m.login.password", "password": PASSWORD,
		"identifier": {"type": "m.id.user", "user": user_id},
		"session": challenge["session"]})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn upload(client: &Client<'_>, body: &Value) -> Result<(StatusCode, Value)> {
	let url = client.url("keys/device_signing/upload");
	let response = client.request(Method::POST, &url, body).await?;

	let status = response.status();
	let answer = response.json().await?;

	Ok((status, answer))
}

/// The user's own cross-signing keys as `/keys/query` answers them, by the
/// names an upload gives them.
#[tracing::instrument(level = "debug", skip_all)]
async fn served(client: &Client<'_>, user_id: &UserId) -> Result<Value> {
	let query = json!({"device_keys": {user_id.as_str(): []}});
	let answer = client.post("keys/query", &query).await?;
	let names = ["master_key", "self_signing_key", "user_signing_key"];

	let keys = names
		.into_iter()
		.filter_map(|name| {
			let key = answer
				.get(format!("{name}s"))?
				.get(user_id.as_str())?;

			Some((name.to_owned(), key.clone()))
		})
		.collect();

	Ok(keys)
}

fn with(body: &Value, field: &str, value: Value) -> Value {
	let mut body = body.clone();

	body[field] = value;
	body
}
