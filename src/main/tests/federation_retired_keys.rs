#![cfg(test)]

use std::{
	net::TcpListener,
	sync::atomic::{AtomicUsize, Ordering},
};

use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Value, json, to_value};
use tokio::sync::watch::{Receiver, channel};
use tuwunel_core::{
	Config, Result,
	ruma::{
		OwnedServerName, ServerName, ServerSigningKeyId,
		api::federation::device::get_devices::v1::Request, signatures::Ed25519KeyPair, user_id,
	},
};
use tuwunel_service::Services;

use self::{
	config::amend,
	federation::send_as,
	fixture::boot,
	server_keys::{key_document, key_pair},
	stub::{serve, server_name},
};

#[expect(dead_code)] // Only the boot fixture uses it here.
mod client;
#[path = "fixture/config.rs"]
mod config;
#[expect(dead_code)] // Only `send_as` is used here.
mod federation;
mod fixture;
#[expect(dead_code)] // No event is signed here.
#[path = "fixture/server_keys.rs"]
mod server_keys;
#[path = "fixture/stub.rs"]
mod stub;

/// How often the peer was asked for its own keys.
static FETCHES: AtomicUsize = AtomicUsize::new(0);

/// A server's request counts only when signed with a key it still uses.
///
/// Once the server lists the key as retired, only events it signed before are
/// verified with it. A key taken back into use counts again, because the
/// server's keys are fetched before a request is refused. If a notary is asked
/// first and still lists the key as retired, the server itself is asked too.
#[test]
fn a_request_signed_with_a_retired_key_is_refused() -> Result {
	let [certificates, denylist] = stub::OPTIONS;
	let options = [certificates, denylist, "federation.keys.trusted_servers=[]"];

	boot("federation-retired-keys", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let peer = server_name(&listener)?;
	let [first, second] = [key_pair("first")?, key_pair("second")?];
	let (publish, published) = channel(to_value(key_document(&peer, &first)?)?);
	let outdated = json!({ "server_keys": [replacing(&peer, &first, &second)?] });
	let app = Router::new()
		.route("/_matrix/key/v2/server", get(server_keys_document))
		.route("/_matrix/key/v2/query/{server}", get(Json(outdated)))
		.with_state(published);

	let _stub = serve(services, listener, app).await?;
	let status = async |key: &Ed25519KeyPair| {
		let request = Request::new(user_id!("@nobody:localhost").to_owned());

		send_as(services, base, &peer, key, request)
			.await
			.map(|(status, _)| status)
	};

	assert_eq!(status(&first).await?, 200, "the only key");

	publish.send_replace(replacing(&peer, &second, &first)?);

	assert_eq!(status(&second).await?, 200, "the new key");
	assert_eq!(status(&first).await?, 403, "the retired key");

	let first_id = format!("ed25519:{}", first.version());
	let held = services
		.server_keys
		.verify_key_exists(&peer, <&ServerSigningKeyId>::try_from(first_id.as_str())?)
		.await;

	assert!(held, "the retired key no longer verifies events");

	publish.send_replace(replacing(&peer, &first, &second)?);

	assert_eq!(status(&first).await?, 200, "the key taken back into use");
	assert_eq!(status(&second).await?, 403, "the key retired in its place");

	// The peer is its own notary here, and as one it answers out of date.
	amend(services, |config| asking_first(config, Some(peer.clone())))?;
	publish.send_replace(replacing(&peer, &second, &first)?);

	let asked = fetches();

	assert_eq!(status(&second).await?, 200, "a notary knows the key only as retired");
	assert_eq!(fetches(), asked.saturating_add(1), "the server was asked once after its notary");

	amend(services, |config| asking_first(config, None))?;

	assert_eq!(status(&first).await?, 403, "a retired key no notary knows");
	assert_eq!(
		fetches(),
		asked.saturating_add(2),
		"the server was asked once in place of a notary"
	);

	amend(services, |config| asking_only(config, peer.clone()))?;

	assert_eq!(status(&first).await?, 403, "a key retired here, and in use by a notary's word");
	assert_eq!(
		fetches(),
		asked.saturating_add(2),
		"the server was asked though only notaries may be"
	);

	Ok(())
}

/// The key document of a server that replaced one key with another.
///
/// Its signature does not cover the retired key; the server under test takes a
/// document on the word of the connection it came over.
fn replacing(peer: &ServerName, key: &Ed25519KeyPair, retired: &Ed25519KeyPair) -> Result<Value> {
	let retired = to_value(key_document(peer, retired)?)?["verify_keys"]
		.as_object()
		.into_iter()
		.flatten()
		.map(|(key_id, key)| (key_id.clone(), json!({ "key": key["key"], "expired_ts": 1 })))
		.collect();

	let mut document = to_value(key_document(peer, key)?)?;

	document["old_verify_keys"] = Value::Object(retired);

	Ok(document)
}

async fn server_keys_document(State(published): State<Receiver<Value>>) -> Json<Value> {
	FETCHES.fetch_add(1, Ordering::Relaxed);

	Json(published.borrow().clone())
}

fn asking_first(mut config: Config, notary: Option<OwnedServerName>) -> Config {
	config.federation.keys.trusted_servers = notary.into_iter().collect();
	config.federation.keys.query_trusted_servers_first = true;
	config
}

fn asking_only(mut config: Config, notary: OwnedServerName) -> Config {
	config.federation.keys.trusted_servers = vec![notary];
	config.federation.keys.only_query_trusted_servers = true;
	config
}

fn fetches() -> usize { FETCHES.load(Ordering::Relaxed) }
