#![cfg(test)]

use std::{
	fs::write,
	iter::{empty, once},
};

use futures::StreamExt;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{UserId, api::appservice::Registration},
};
use tuwunel_service::{Services, users::NewDevice};

use self::{
	bridge::Bridge,
	client::{Client, PASSWORD, register, register_account},
	cross_signing::{SigningKey, signing_keys},
	fixture::boot,
	signing_upload::{password_auth, served, upload, with_field},
};

#[path = "appservice/bridge.rs"]
mod bridge;
#[expect(dead_code)] // These uploads need no room.
mod client;
#[path = "fixture/cross_signing.rs"]
mod cross_signing;
mod fixture;
#[path = "client/signing_upload.rs"]
mod signing_upload;

const ADMIN_TOKEN: &str = "cross-signing-protection-admin-access-token";
const ALICE_TOKEN: &str = "cross-signing-protection-alice-access-token";
const SECOND_TOKEN: &str = "cross-signing-protection-second-access-token";
const BOB_TOKEN: &str = "cross-signing-protection-bob-access-token";
const GONE_TOKEN: &str = "cross-signing-protection-gone-access-token";
const BACK_TOKEN: &str = "cross-signing-protection-back-access-token";
const MAS_SECRET: &str = "cross-signing-protection-mas-secret";

const SECOND: &str = "SECOND";

const BRIDGE: Bridge<'_> = Bridge {
	id: "cross-signing-protection",
	token: "cross-signing-protection-bridge-token",
	sender_localpart: "protection-bridge",
	users: Some("@puppet_.*:localhost"),
	aliases: None,
};

/// Nobody replaces the cross-signing keys of an account the operator protects.
///
/// Each case protects its accounts as an operator does, by a reload that adds
/// a file listing them, and lifts the protection by a reload without it.
#[test]
fn protected_keys_are_never_replaced() -> Result {
	let secret =
		cfg!(feature = "mas").then(|| format!("authentication.mas_secret=\"{MAS_SECRET}\""));

	boot("cross-signing-protection", secret.as_deref(), exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let client = |token| Client { services, base, token };
	let admin = register(services, "operator", ADMIN_TOKEN).await?;
	let alice = register_account(services, "alice", PASSWORD).await?;
	let bob = register(services, "bob", BOB_TOKEN).await?;
	let gone = register(services, "gone", GONE_TOKEN).await?;

	services.admin.make_user_admin(&admin).await?;

	add_device(services, &alice, "FIRST", ALICE_TOKEN).await?;

	a_second_client_resets_nothing(&client(ALICE_TOKEN), &client(SECOND_TOKEN), &alice).await?;
	other_accounts_reset_as_before(&client(BOB_TOKEN), &bob, &alice).await?;
	a_bridge_replaces_no_protected_keys(&client(BRIDGE.token)).await?;
	no_protected_reset_is_approved(services, base, [&alice, &bob]).await?;
	protection_outlives_the_account(&client(GONE_TOKEN), &client(BACK_TOKEN), &gone).await
}

/// A reset from a new session is refused before any authentication, and one
/// that was authenticated before is refused as well.
///
/// The first keys are set up while the account is protected already, the last
/// of them later and with the password. The new session still works: it uploads
/// its own keys and gets verified. Only lifting the protection lets the reset
/// through.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_second_client_resets_nothing(
	first: &Client<'_>,
	second: &Client<'_>,
	alice: &UserId,
) -> Result {
	let services = first.services;
	let [root, self_signing, user_signing] =
		[SigningKey::new()?, SigningKey::new()?, SigningKey::new()?];

	let keys = json!({
		"master_key": root.object(alice, "master"),
		"self_signing_key": root.sign(alice, self_signing.object(alice, "self_signing"))?,
		"user_signing_key": root.sign(alice, user_signing.object(alice, "user_signing"))?,
	});

	let first_keys = json!({
		"master_key": keys["master_key"],
		"self_signing_key": keys["self_signing_key"],
	});

	let missing = json!({"user_signing_key": keys["user_signing_key"]});

	protect(services, &[alice]).await?;
	expect(first, &first_keys, StatusCode::OK, "first keys").await?;

	let missing = authenticated(first, alice, &missing).await?;

	expect(first, &missing, StatusCode::OK, "a missing key, with the password").await?;

	lift(services).await?;
	add_device(services, alice, SECOND, SECOND_TOKEN).await?;

	let reset = signing_keys(alice)?;
	let authenticated = authenticated(second, alice, &reset).await?;

	protect(services, &[alice]).await?;

	let before = services.globals.current_count();

	refused(second, &reset, "a reset").await?;
	refused(second, &authenticated, "a reset with the password").await?;

	let announced = services
		.users
		.keys_changed(alice, before, None)
		.count()
		.await;

	assert_eq!(announced, 0, "a refused reset was announced");
	assert_eq!(served(first, alice).await?, keys);
	expect(second, &keys, StatusCode::OK, "the stored keys sent again").await?;
	verified(second, alice, &self_signing).await?;

	lift(services).await?;
	resets(second, alice, &reset).await?;

	protect(services, &[alice]).await?;
	refused(second, &keys, "the first keys, once protected again").await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn verified(client: &Client<'_>, alice: &UserId, self_signing: &SigningKey) -> Result {
	let device = SigningKey::new()?;
	let keys = json!({
		"user_id": alice,
		"device_id": SECOND,
		"algorithms": ["m.olm.v1.curve25519-aes-sha2"],
		"keys": {format!("ed25519:{SECOND}"): device.public_key},
		"signatures": {},
	});

	client
		.post("keys/upload", &json!({"device_keys": keys}))
		.await?;

	let signed = self_signing.sign(alice, keys)?;
	let answer = client
		.post("keys/signatures/upload", &json!({alice.as_str(): {SECOND: signed}}))
		.await?;

	assert_eq!(answer, json!({"failures": {}}), "the new session was not verified");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn other_accounts_reset_as_before(
	client: &Client<'_>,
	bob: &UserId,
	alice: &UserId,
) -> Result {
	protect(client.services, &[alice]).await?;
	expect(client, &signing_keys(bob)?, StatusCode::OK, "first keys").await?;
	resets(client, bob, &signing_keys(bob)?).await
}

/// An appservice that manages devices replaces keys without authentication, but
/// not those of a protected account.
///
/// The same user's keys are replaced first, while the account is unprotected.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_bridge_replaces_no_protected_keys(bridge: &Client<'_>) -> Result {
	let services = bridge.services;
	let server_name = services.globals.server_name();
	let puppet = UserId::parse_with_server_name("puppet_carol", server_name)?;
	let registration = Registration {
		device_management: true,
		..BRIDGE.registration(true)
	};

	services
		.appservice
		.register_appservice(registration)
		.await?;

	services.users.create(&puppet, None, None).await?;

	let url = format!("{}?user_id={puppet}", bridge.url("keys/device_signing/upload"));
	let upload = async |keys: &Value| {
		bridge
			.post_url(&url, keys)
			.await
			.map(|response| response.status())
	};

	let keys = signing_keys(&puppet)?;

	lift(services).await?;
	assert_eq!(upload(&signing_keys(&puppet)?).await?, StatusCode::OK, "first keys");
	assert_eq!(upload(&keys).await?, StatusCode::OK, "a reset while unprotected");

	protect(services, &[&puppet]).await?;
	assert_eq!(upload(&signing_keys(&puppet)?).await?, StatusCode::FORBIDDEN, "a reset");
	assert_eq!(upload(&keys).await?, StatusCode::OK, "the stored keys sent again");

	Ok(())
}

/// Neither MAS nor a server admin approves a reset for a protected account.
///
/// Both approve one for the second account, which is not protected.
#[tracing::instrument(level = "debug", skip_all)]
async fn no_protected_reset_is_approved(
	services: &Services,
	base: &str,
	[alice, bob]: [&UserId; 2],
) -> Result {
	let client = |token| Client { services, base, token };
	let mas = async |user_id: &UserId| {
		let url = format!("{base}/_synapse/mas/allow_cross_signing_reset");
		let body = json!({"localpart": user_id.localpart()});

		approval(&client(MAS_SECRET), user_id, &url, &body).await
	};

	let admin = async |user_id: &UserId| {
		let url = format!(
			"{base}/_synapse/admin/v1/users/{user_id}/\
			 _allow_cross_signing_replacement_without_uia"
		);

		approval(&client(ADMIN_TOKEN), user_id, &url, &json!({})).await
	};

	protect(services, &[alice]).await?;

	if cfg!(feature = "mas") {
		assert_eq!(mas(alice).await?, (StatusCode::FORBIDDEN, false), "by MAS");
		assert_eq!(mas(bob).await?, (StatusCode::OK, true), "by MAS, unprotected");
	}

	if cfg!(feature = "synapse_admin") {
		assert_eq!(admin(alice).await?, (StatusCode::FORBIDDEN, false), "by an admin");
		assert_eq!(admin(bob).await?, (StatusCode::OK, true), "by an admin, unprotected");
	}

	Ok(())
}

/// Asks for the approval of a reset; returns the status and whether an approval
/// was recorded, which it takes back.
#[tracing::instrument(level = "debug", skip_all)]
async fn approval(
	client: &Client<'_>,
	user_id: &UserId,
	url: &str,
	body: &Value,
) -> Result<(StatusCode, bool)> {
	let window = &client.services.db["oidccskeybypass_userid"];
	let status = client.post_url(url, body).await?.status();
	let recorded = window.get(user_id).await.is_ok();

	window.remove(user_id);

	Ok((status, recorded))
}

/// Erasing a protected account succeeds and keeps its keys, and a user who gets
/// it back still cannot replace them.
///
/// Both clients are the same user's: `before` until the erasure, which ends its
/// session, and `after` once the account is reactivated.
#[tracing::instrument(level = "debug", skip_all)]
async fn protection_outlives_the_account(
	before: &Client<'_>,
	after: &Client<'_>,
	gone: &UserId,
) -> Result {
	let services = before.services;
	let keys = signing_keys(gone)?;

	protect(services, &[gone]).await?;
	expect(before, &keys, StatusCode::OK, "first keys").await?;
	services
		.deactivate
		.full_deactivate(gone, true)
		.await?;

	assert!(services.users.reactivate_account(gone).await?, "the account was still active");
	add_device(services, gone, "BACK", BACK_TOKEN).await?;

	assert_eq!(served(after, gone).await?, keys);
	refused(after, &signing_keys(gone)?, "a reset after the account came back").await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn add_device(
	services: &Services,
	user_id: &UserId,
	device_id: &str,
	token: &str,
) -> Result {
	let new_device = NewDevice {
		device_id: Some(device_id.into()),
		access_token: Some(token),
		..Default::default()
	};

	services
		.users
		.create_device(user_id, new_device)
		.await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn protect(services: &Services, users: &[&UserId]) -> Result {
	let path = services
		.server
		.config
		.database_path
		.join("protected.toml");

	let users = json!(users);

	write(&path, format!("[global.encryption]\ncross_signing_protected_users = {users}\n"))?;
	services
		.config
		.reload(once(path.as_path()))
		.await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn lift(services: &Services) -> Result {
	services.config.reload(empty()).await?;

	Ok(())
}

/// Replaces an unprotected user's keys with the password, and reads them back.
#[tracing::instrument(level = "debug", skip_all)]
async fn resets(client: &Client<'_>, user_id: &UserId, reset: &Value) -> Result {
	let authenticated = authenticated(client, user_id, reset).await?;

	expect(client, &authenticated, StatusCode::OK, "a reset with the password").await?;
	assert_eq!(&served(client, user_id).await?, reset);

	Ok(())
}

/// The reset with the password stage the server asked for.
#[tracing::instrument(level = "debug", skip_all)]
async fn authenticated(client: &Client<'_>, user_id: &UserId, reset: &Value) -> Result<Value> {
	let challenge = expect(client, reset, StatusCode::UNAUTHORIZED, "no password yet").await?;

	Ok(with_field(reset, "auth", password_auth(user_id, &challenge)))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refused(client: &Client<'_>, body: &Value, case: &str) -> Result {
	let answer = expect(client, body, StatusCode::FORBIDDEN, case).await?;

	assert_eq!(answer["errcode"], "M_FORBIDDEN", "{case}: {answer}");
	assert_eq!(answer.get("flows"), None, "{case}: {answer}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn expect(
	client: &Client<'_>,
	body: &Value,
	expected: StatusCode,
	case: &str,
) -> Result<Value> {
	let (status, answer) = upload(client, body).await?;

	assert_eq!(status, expected, "{case}: {answer}");

	Ok(answer)
}
