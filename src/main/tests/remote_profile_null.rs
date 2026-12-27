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

use axum::{
	Json, Router,
	extract::{RawQuery, State},
	routing::get,
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel::Args;
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_service::{Services, federation::Classification};

use self::{
	client::register,
	fixture::{DatabasePath, boot_at},
	phases::{child_phase, run_phases},
	refused::refused,
	stub::{serve, server_name},
};

#[path = "client/answered.rs"]
mod answered;
#[expect(
	dead_code,
	reason = "only the readiness probe and registration are needed from the shared harness"
)]
mod client;
#[expect(dead_code)] // Every phase reopens one database, so only `boot_at` is used.
mod fixture;
#[path = "fixture/phases.rs"]
mod phases;
#[path = "client/refused.rs"]
mod refused;
#[path = "fixture/stub.rs"]
mod stub;

const PEER_FILE: &str = "peer";
const READER_TOKEN: &str = "remote-profile-null-reader-token";

/// Legacy null profile rows remain refreshable across a process restart.
///
/// Full and field client reads publish valid replacements fetched from a peer,
/// whose answer clears a failure recorded before it.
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
	let peer = server_name(&listener)?;
	let user = UserId::parse(format!("@remote:{peer}"))?;
	let bare = UserId::parse(format!("@bare:{peer}"))?;
	let rows = &services.db["useridprofilekey_value"];

	if seed {
		register(services, "reader", READER_TOKEN).await?;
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

	services
		.federation
		.record_failure(&peer, Classification::Transient);

	for expected in 1..=2 {
		services
			.profile
			.fetch_remote_profile(&user)
			.await?;

		assert_eq!(services.profile.displayname(&user).await?, "Before");
		assert_eq!(requests.load(Ordering::SeqCst), expected);
		assert_eq!(services.globals.current_count(), before);
	}

	assert!(
		!services.federation.peer_has_failures(&peer).await,
		"an answer left the failure"
	);

	// A null the peer sent and a field it left out are both unset to a reader here.
	for unset in [&user, &bare] {
		let reply = services
			.client
			.clients
			.default
			.get(format!("{base}/_matrix/client/v3/profile/{unset}/avatar_url"))
			.bearer_auth(READER_TOKEN)
			.send()
			.await?;

		refused(reply, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;

		assert!(services.users.exists(unset).await, "{unset} was never fetched");
	}

	if seed {
		return Ok(());
	}

	let profile = read(services, base, &path).await?;

	assert_eq!(profile["displayname"], "After");
	assert_eq!(profile["avatar_url"], "mxc://remote.example/new");
	assert_eq!(requests.load(Ordering::SeqCst), 4);
	assert!(services.globals.current_count() > before);

	let after = services.globals.current_count();
	let field = read(services, base, &format!("{path}/avatar_url")).await?;

	assert_eq!(field["avatar_url"], "mxc://remote.example/new");
	assert_eq!(requests.load(Ordering::SeqCst), 5);
	assert_eq!(services.globals.current_count(), after);

	Ok(())
}

/// Answers for the counted user with a null avatar, then with a changed profile.
///
/// The bare user's profile is always empty. It is left out of the count, since
/// a read of it would otherwise move the other user on to its next answer.
async fn answer(
	State(requests): State<Arc<AtomicUsize>>,
	RawQuery(query): RawQuery,
) -> Json<Value> {
	if query.is_some_and(|query| query.contains("bare")) {
		return Json(json!({}));
	}

	let request = requests.fetch_add(1, Ordering::SeqCst);
	let profile = match request {
		| 0..=2 => json!({"displayname": "Before", "avatar_url": null}),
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
