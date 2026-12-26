#![cfg(test)]

use std::{
	future::{pending, ready},
	net::TcpListener,
	time::{Duration, Instant},
};

use axum::{Json, Router};
use serde_json::{Value, from_value, json};
use tuwunel_core::{
	Result,
	config::Config,
	ruma::{OwnedServerName, UserId, events::room::member::MembershipState, room_id, user_id},
};
use tuwunel_service::{Services, federation::ShouldAttempt};

use self::{
	client::{Client, register, register_account},
	config::amend,
	cross_signing::{SigningKey, signing_keys},
	fixture::boot,
	state_cache::membership_update,
	stub::{Stub, serve, server_name},
};

#[expect(dead_code)] // These queries need no room.
mod client;
#[path = "fixture/config.rs"]
mod config;
#[path = "fixture/cross_signing.rs"]
mod cross_signing;
mod fixture;
#[path = "fixture/state_cache.rs"]
mod state_cache;
#[path = "fixture/stub.rs"]
mod stub;

const ALICE_TOKEN: &str = "client-key-queries-alice-access-token";
const BOB_TOKEN: &str = "client-key-queries-bob-access-token";
const CAROL_TOKEN: &str = "client-key-queries-carol-access-token";

// Far above the waits asked for, and below the bound met without them.
const PROMPT: Duration = Duration::from_secs(10);

/// Checks what a client learns from `/keys/query` and `/keys/claim`.
///
/// Neither waits for a silent server longer than the client or the
/// configuration allows. A name nobody here knows is left out. Nobody learns
/// who else signed a root key, here or on another server.
#[test]
fn key_queries_follow_the_client() -> Result {
	boot("client-key-queries", stub::OPTIONS, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let alice = register(services, "alice", ALICE_TOKEN).await?;
	let client = Client { services, base, token: ALICE_TOKEN };

	waits_end_in_time(&client).await?;
	only_unknown_users_are_left_out(&client, &alice).await?;
	only_the_owners_and_ones_own_signatures_show(services, base, &alice).await?;
	other_servers_signatures_are_filtered(&client, &alice).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn waits_end_in_time(client: &Client<'_>) -> Result {
	let services = client.services;

	for (configured, requested) in [(30, 200), (1, 60_000)] {
		let (silent, _stub) = silent_server(services).await?;
		let bob = format!("@bob:{silent}");
		let requests = [
			("keys/query", json!({"timeout": requested, "device_keys": {&bob: []}})),
			(
				"keys/claim",
				json!({"timeout": requested, "one_time_keys": {&bob: {"D": "signed_curve25519"}}}),
			),
		];

		amend(services, |config| with_keys_timeout(config, configured))?;

		for (path, request) in requests {
			let started = Instant::now();
			let answer = client.post(path, &request).await?;
			let case = format!("{path}, {configured} s configured, {requested} ms requested");

			let elapsed = started.elapsed();

			assert!(elapsed < PROMPT, "{case}: {elapsed:?}");
			assert!(answer["failures"].get(silent.as_str()).is_some(), "{case}: {answer}");
		}

		let verdict = services.federation.should_attempt(&silent).await;

		assert!(
			!matches!(verdict, ShouldAttempt::No { .. }),
			"a wait cut short counted against the server: {verdict:?}"
		);
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn only_unknown_users_are_left_out(client: &Client<'_>, alice: &UserId) -> Result {
	let services = client.services;
	let nobody = user_id!("@nobody:localhost");
	let joined = user_id!("@joined:localhost");
	let invited = user_id!("@invited:localhost");
	let bridged = user_id!("@bridge_dave:localhost");
	let plain = register_account(services, "plain", client::PASSWORD).await?;

	seat(services, joined, MembershipState::Join).await?;
	seat(services, invited, MembershipState::Invite).await?;
	register_bridge(services).await?;

	let users = [nobody, joined, invited, bridged, &plain, alice];
	let requested: Value = users
		.map(|user| (user.to_string(), json!([])))
		.into_iter()
		.collect();

	let answer = client
		.post("keys/query", &json!({"device_keys": requested}))
		.await?;

	let answered = &answer["device_keys"];

	assert_eq!(answered.get(nobody.as_str()), None, "an unknown user has an entry");

	for (case, user) in [
		("a joined name without an account", joined),
		("an invited name without an account", invited),
		("a name in a bridge's namespace", bridged),
		("an account without devices", &plain),
	] {
		assert_eq!(answered.get(user.as_str()), Some(&json!({})), "{case}");
	}

	assert!(answered.get(alice.as_str()).is_some(), "the sender has no entry");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn only_the_owners_and_ones_own_signatures_show(
	services: &Services,
	base: &str,
	alice: &UserId,
) -> Result {
	let bob = register(services, "bob", BOB_TOKEN).await?;

	register(services, "carol", CAROL_TOKEN).await?;

	let of = |token| Client { services, base, token };
	let upload = async |token, keys| {
		of(token)
			.post("keys/device_signing/upload", keys)
			.await
	};

	let mut alices = signing_keys(alice)?;

	// A client also signs its root key with its device, which nothing here checks.
	alices["master_key"]["signatures"] = json!({alice.as_str(): {"ed25519:DEVICE": "unchecked"}});
	upload(ALICE_TOKEN, &alices).await?;

	let root = SigningKey::new()?;
	let user_signing = SigningKey::new()?;
	let bobs = json!({
		"master_key": root.object(&bob, "master"),
		"user_signing_key": root.sign(&bob, user_signing.object(&bob, "user_signing"))?,
	});

	upload(BOB_TOKEN, &bobs).await?;

	let signed = user_signing.sign(&bob, alices["master_key"].clone())?;
	let key_id = alices["master_key"]["keys"]
		.as_object()
		.and_then(|keys| keys.values().next())
		.and_then(Value::as_str)
		.expect("the root key's public key")
		.to_owned();

	let answer = of(BOB_TOKEN)
		.post("keys/signatures/upload", &json!({alice.as_str(): {&key_id: signed}}))
		.await?;

	assert_eq!(answer, json!({"failures": {}}), "Bob's signature was refused");

	let query = json!({"device_keys": {alice.as_str(): []}});
	let signers = async |token| -> Result<Vec<String>> {
		let answer = of(token).post("keys/query", &query).await?;

		Ok(signers_of(&answer["master_keys"][alice.as_str()]))
	};

	assert_eq!(signers(ALICE_TOKEN).await?, [alice.as_str()], "the owner");
	assert_eq!(signers(BOB_TOKEN).await?, [alice.as_str(), bob.as_str()], "the signer");
	assert_eq!(signers(CAROL_TOKEN).await?, [alice.as_str()], "someone else");

	let stored = services
		.users
		.get_master_key(alice, &|_| true)
		.await?;

	let stored: Value = stored.deserialize_as_unchecked()?;

	assert!(stored["signatures"].get(bob.as_str()).is_some(), "Bob's signature was lost");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn other_servers_signatures_are_filtered(client: &Client<'_>, alice: &UserId) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let bob = format!("@bob:{}", server_name(&listener)?);
	let bob_id = UserId::parse(&bob)?;
	let signatures = json!({&bob: {"ed25519:D": "own"}, "@eve:elsewhere.test": {"ed25519:E": "x"},
		alice.as_str(): {"ed25519:A": "mine"}});

	let signed = |mut key: Value| {
		key["extra"] = json!("kept");
		key["signatures"] = signatures.clone();
		key
	};

	let root = signed(SigningKey::new()?.object(&bob_id, "master"));
	let own = signed(SigningKey::new()?.object(&bob_id, "self_signing"));
	let device = signed(json!({"user_id": bob, "device_id": "D", "algorithms": [], "keys": {}}));

	let answer = json!({"device_keys": {&bob: {"D": device}}, "master_keys": {&bob: root},
		"self_signing_keys": {&bob: own}});

	let app = Router::new().fallback(move || ready(Json(answer)));
	let _stub = serve(client.services, listener, app).await?;
	let answer = client
		.post("keys/query", &json!({"device_keys": {&bob: []}}))
		.await?;

	let keys = [
		&answer["master_keys"][&bob],
		&answer["self_signing_keys"][&bob],
		&answer["device_keys"][&bob]["D"],
	];

	for key in keys {
		assert_eq!(signers_of(key), [alice.as_str(), &bob], "another server's key: {key}");
		assert_eq!(key["extra"], "kept", "a field the signatures cover was dropped");
	}

	Ok(())
}

fn signers_of(key: &Value) -> Vec<String> {
	key["signatures"]
		.as_object()
		.into_iter()
		.flat_map(|signatures| signatures.keys().cloned())
		.collect()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn silent_server(services: &Services) -> Result<(OwnedServerName, Stub)> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let name = server_name(&listener)?;
	let app = Router::new().fallback(pending::<()>);

	let stub = serve(services, listener, app).await?;

	Ok((name, stub))
}

fn with_keys_timeout(mut config: Config, seconds: u64) -> Config {
	config.federation.transport.keys_timeout = seconds;
	config
}

#[tracing::instrument(level = "debug", skip_all)]
async fn seat(services: &Services, user_id: &UserId, membership: MembershipState) -> Result {
	let count = services.globals.next_count();
	let update = membership_update(room_id!("!seats:localhost"), user_id, membership, *count);

	services
		.state_cache
		.update_membership(update)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register_bridge(services: &Services) -> Result {
	let users = json!([{"exclusive": true, "regex": "@bridge_.*:localhost"}]);
	let registration = json!({
		"id": "bridge", "url": null, "as_token": "client-key-queries-as",
		"hs_token": "client-key-queries-hs", "sender_localpart": "bridge",
		"namespaces": {"users": users, "aliases": [], "rooms": []},
	});

	services
		.appservice
		.register_appservice(from_value(registration)?)
		.await
}
