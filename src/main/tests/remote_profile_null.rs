#![cfg(test)]

use std::{
	fs::{read_to_string, write},
	iter::once,
	net::TcpListener,
	path::Path,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
};

use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Value, json};
use tuwunel::Args;
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_service::Services;

use self::{
	fixture::{DatabasePath, boot_at},
	phases::{child_phase, run_phases},
	stub::{serve, server_name},
};

#[expect(
	dead_code,
	reason = "only the readiness probe is needed from the shared harness"
)]
mod client;
#[expect(dead_code)] // Every phase reopens one database, so only `boot_at` is used.
mod fixture;
#[path = "fixture/phases.rs"]
mod phases;
#[path = "fixture/stub.rs"]
mod stub;

const PEER_FILE: &str = "peer";

/// Legacy null profile rows remain refreshable across a process restart.
///
/// Full and field client reads publish valid replacements fetched from a peer.
#[test]
fn remote_null_profiles_survive_refresh_and_reopen() -> Result {
	if let Some((phase, database)) = child_phase() {
		return boot(&database, phase == "seed");
	}

	let database = DatabasePath(Args::test_database_path("remote-profile-null"));

	run_phases(&database.0, &["seed", "reopen"]).map(drop)
}

fn boot(database: &Path, seed: bool) -> Result {
	let tests: &[&str] = if seed { &["fresh"] } else { &[] };
	let options = once("federation.loopback=true").chain(stub::OPTIONS);

	boot_at(database, tests, options, async |services, base| {
		let listener = peer_listener(database, seed)?;

		exercise(services, base, listener, seed).await
	})
}

/// Binds the peer's listener.
///
/// The seeded user is named for its address, so the reopening phase binds the
/// one the seeding phase wrote down.
#[tracing::instrument(level = "debug")]
fn peer_listener(database: &Path, seed: bool) -> Result<TcpListener> {
	let path = database.join(PEER_FILE);

	if !seed {
		return Ok(TcpListener::bind(read_to_string(path)?)?);
	}

	let listener = TcpListener::bind(("127.0.0.1", 0))?;

	write(path, listener.local_addr()?.to_string())?;

	Ok(listener)
}

async fn exercise(services: &Services, base: &str, listener: TcpListener, seed: bool) -> Result {
	let user = UserId::parse(format!("@remote:{}", server_name(&listener)?))?;
	let rows = &services.db["useridprofilekey_value"];

	if seed {
		services.users.create(&user, None, None).await?;
		rows.put_raw((&user, "displayname"), br#""Before""#);
		rows.put_raw((&user, "avatar_url"), b"null");
	}

	let avatar: Value = services
		.profile
		.profile_key(&user, &"avatar_url".into())
		.await?;

	assert_eq!(avatar, Value::Null, "legacy null must survive reopening");

	let requests = Arc::new(AtomicUsize::new(0));
	let app = Router::new()
		.route("/_matrix/federation/v1/query/profile", get(answer))
		.with_state(requests.clone());

	let _stub = serve(services, listener, app).await?;

	let path = format!("profile/{user}");
	let before = services.globals.current_count();

	for expected in 1..=2 {
		services
			.profile
			.fetch_remote_profile(&user)
			.await?;

		assert_eq!(services.profile.displayname(&user).await?, "Before");
		assert_eq!(requests.load(Ordering::SeqCst), expected);
		assert_eq!(services.globals.current_count(), before);
	}

	if seed {
		return Ok(());
	}

	let profile = read(services, base, &path).await?;

	assert_eq!(profile["displayname"], "After");
	assert_eq!(profile["avatar_url"], "mxc://remote.example/new");
	assert_eq!(requests.load(Ordering::SeqCst), 3);
	assert!(services.globals.current_count() > before);

	let after = services.globals.current_count();
	let field = read(services, base, &format!("{path}/avatar_url")).await?;

	assert_eq!(field["avatar_url"], "mxc://remote.example/new");
	assert_eq!(requests.load(Ordering::SeqCst), 4);
	assert_eq!(services.globals.current_count(), after);

	Ok(())
}

async fn answer(State(requests): State<Arc<AtomicUsize>>) -> Json<Value> {
	let request = requests.fetch_add(1, Ordering::SeqCst);
	let profile = match request {
		| 0 | 1 => json!({"displayname": "Before", "avatar_url": null}),
		| _ => json!({"displayname": "After", "avatar_url": "mxc://remote.example/new"}),
	};

	Json(profile)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn read(services: &Services, base: &str, path: &str) -> Result<Value> {
	let response = services
		.client
		.clients
		.default
		.get(format!("{base}/_matrix/client/v3/{path}"))
		.send()
		.await?;

	let status = response.status();
	let body = response.json().await?;

	assert!(status.is_success(), "{path}: {status}: {body}");

	Ok(body)
}
