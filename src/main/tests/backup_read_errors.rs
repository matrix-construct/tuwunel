#![cfg(test)]

use std::{
	fs::{read, remove_dir_all},
	net::TcpListener,
	sync::atomic::Ordering,
};

use futures::future::join;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{
	Result, err,
	itertools::Itertools,
	ruma::{UserId, api::client::backup::BackupAlgorithm, serde::Raw},
	utils::{math::u64_from_usize_saturating, random_string},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register, wait_until_ready},
	table_files::{overwrite_at, tables},
};

#[expect(
	dead_code,
	reason = "the shared client harness exposes helpers used by sibling integration tests"
)]
mod client;

#[path = "fixture/table_files.rs"]
mod table_files;

const ACCESS_TOKEN: &str = "backup-read-errors-test-access-token";

// Its row outweighs the rest of the table file.
const LARGE_KEY: usize = 256 * 1024;

const UNREADABLE_TOKEN: &str = "backup-read-errors-unreadable-token";

/// Clients treat `M_NOT_FOUND` from the backup endpoints as a deleted backup
/// and stop uploading keys to it, so only a missing version may answer it; an
/// unreadable one must surface as a server error.
#[test]
fn backup_read_errors_are_not_reported_as_missing() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let port = listener.local_addr()?.port();
	let db_path = Args::test_database_path("backup-read-errors");
	let args = Args::default_test(&["fresh", "cleanup"])
		.with_database_path(&db_path)
		.with_loopback_listener(port)
		.with_option("listening=true")
		// Debug builds read each new table file back, which would leave the
		// damaged blocks below in the cache; without one, reads hit the file.
		.with_option("rocksdb.cache_capacity_mb=0.0");

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let result = runtime.block_on(async {
		let services = async_start(&server).await?;
		let base = format!("http://127.0.0.1:{port}");

		drop(listener);

		let exercise_task = async {
			let outcome = exercise(&services, &base).await;
			let shutdown = server.server.shutdown();

			outcome.and(shutdown)
		};

		let (run_result, outcome) = join(async_run(&server), exercise_task).await;

		drop(services);
		async_stop(&server).await?;
		run_result?;

		outcome
	});

	drop(runtime);
	drop(remove_dir_all(&db_path));

	result
}

async fn exercise(services: &Services, base: &str) -> Result {
	wait_until_ready(services, base).await?;

	let user_id = register(services, "backup_reader", ACCESS_TOKEN).await?;
	let user: &UserId = &user_id;
	let client = Client { services, base, token: ACCESS_TOKEN };
	let room = format!("!backup:{}", services.globals.server_name());
	let room_keys = format!("room_keys/keys/{room}");
	let key_paths = ["room_keys/keys", room_keys.as_str()];
	let keys = json!({ "rooms": { &room: { "sessions": { "session": key_data() } } } });

	let (status, body) = call(&client, Method::GET, "room_keys/version", None).await?;
	assert_not_found(status, &body);

	let (status, body) = call(&client, Method::GET, "room_keys/version/1", None).await?;
	assert_not_found(status, &body);

	let (status, body) =
		call(&client, Method::PUT, "room_keys/keys?version=1", Some(&keys)).await?;
	assert_not_found(status, &body);

	for path in key_paths {
		let path = format!("{path}?version=1");
		let (status, body) = call(&client, Method::GET, &path, None).await?;

		assert_not_found(status, &body);
	}

	let update = serde_json::to_value(algorithm())?;
	let (status, body) = call(&client, Method::PUT, "room_keys/version/1", Some(&update)).await?;
	assert_not_found(status, &body);

	let version = services
		.key_backups
		.create_backup(user, &algorithm())
		.await?;

	let path = format!("room_keys/version/{version}");
	let (status, body) = call(&client, Method::GET, &path, None).await?;
	assert_eq!(status, StatusCode::OK, "{body}");

	// An empty version answers the empty result, not a missing backup.
	let empty_results = [json!({ "rooms": {} }), json!({ "sessions": {} })];

	for (path, empty) in key_paths.into_iter().zip(empty_results) {
		assert_keys(&client, path, &version, &empty).await?;
	}

	// A key that does not decode is left out, so the rest still restore.
	let put_keys = format!("room_keys/keys?version={version}");
	let (status, body) = call(&client, Method::PUT, &put_keys, Some(&keys)).await?;

	assert_eq!(status, StatusCode::OK, "{body}");

	let backupkeyid_backup = &services.db["backupkeyid_backup"];
	let damaged = (user, version.as_str(), room.as_str(), "damaged");

	backupkeyid_backup.put_raw(damaged, b"not-json");

	let readable = [keys.clone(), keys["rooms"][&room].clone()];

	for (path, readable) in key_paths.into_iter().zip(readable) {
		assert_keys(&client, path, &version, &readable).await?;
	}

	let backupid_algorithm = &services.db["backupid_algorithm"];
	let mut failures = Vec::new();
	for (case, invalid_bytes) in [
		("invalid JSON syntax", b"not-json".as_slice()),
		("truncated JSON", b"{".as_slice()),
		("invalid UTF-8", b"\x80".as_slice()),
	] {
		backupid_algorithm.put_raw((user, version.as_str()), invalid_bytes);

		for path in [path.as_str(), "room_keys/version"] {
			let (status, body) = call(&client, Method::GET, path, None).await?;
			if status != StatusCode::INTERNAL_SERVER_ERROR {
				failures.push((case, status, body));
			}
		}
	}

	backupid_algorithm.put_raw((user, version.as_str()), algorithm().json().get());

	// A version name that cannot be decoded is the only row for this user. Builds
	// without debug assertions used to skip it and answer M_NOT_FOUND.
	let unreadable = register(services, "backup_unreadable", UNREADABLE_TOKEN).await?;
	let unreadable_client = Client { services, base, token: UNREADABLE_TOKEN };
	let key = [unreadable.as_bytes(), b"\xFF\x80"].concat();
	backupid_algorithm.insert(&key, b"{}");

	for (case, method, path, body) in [
		("latest version", Method::GET, "room_keys/version", None),
		("add keys", Method::PUT, "room_keys/keys?version=1", Some(&keys)),
	] {
		let (status, body) = call(&unreadable_client, method, path, body).await?;
		if status != StatusCode::INTERNAL_SERVER_ERROR {
			failures.push((case, status, body));
		}
	}

	assert!(failures.is_empty(), "unreadable backup metadata must return 500: {failures:?}");

	// Another account's unreadable row must not affect this account's backup.
	let (status, body) = call(&client, Method::GET, "room_keys/version", None).await?;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["version"], version, "{body}");

	delete_past_a_damaged_block(&client, user, &room).await?;

	// Damage the tables last, because every later read of those columns fails.
	let stored = services
		.key_backups
		.create_backup(user, &algorithm())
		.await?;

	let etag = services
		.key_backups
		.get_etag(user, &version)
		.await?;

	damage(services, "backupkeyid_backup")?;

	for method in [Method::GET, Method::DELETE] {
		for path in key_paths {
			let path = format!("{path}?version={version}");
			let (status, body) = call(&client, method.clone(), &path, None).await?;

			assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{method} {path}: {body}");
		}
	}

	let unmoved = services
		.key_backups
		.get_etag(user, &version)
		.await?;

	assert_eq!(unmoved, etag, "a failed deletion moves no change tag");

	// A storage fault on an existing version must not read as a missing one.
	damage(services, "backupid_algorithm")?;

	let path = format!("room_keys/version/{stored}");
	let (status, body) = call(&client, Method::PUT, &path, Some(&update)).await?;
	assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "unreadable backup on update: {body}");

	let panics = services
		.server
		.metrics
		.requests_panic
		.load(Ordering::Acquire);

	assert_eq!(panics, 0, "requests panicked instead of returning an error");

	Ok(())
}

/// A failed scan leaves every key intact, including those already read.
///
/// The second key's row is a block of its own and most of the table file, so a
/// fault in the middle of the file leaves the first key readable.
#[tracing::instrument(level = "debug", skip_all)]
async fn delete_past_a_damaged_block(client: &Client<'_>, user: &UserId, room: &str) -> Result {
	let services = client.services;
	let version = services
		.key_backups
		.create_backup(user, &algorithm())
		.await?;

	let large = json!({
		"first_message_index": 0,
		"forwarded_count": 0,
		"is_verified": true,
		"session_data": { "ciphertext": random_string(LARGE_KEY) },
	});

	let sessions = json!({ "sessions": { "a": key_data(), "b": large } });
	let keys = json!({ "rooms": { room: &sessions } });
	let put_keys = format!("room_keys/keys?version={version}");
	let (status, body) = call(client, Method::PUT, &put_keys, Some(&keys)).await?;

	assert_eq!(status, StatusCode::OK, "{body}");

	let etag = services
		.key_backups
		.get_etag(user, &version)
		.await?;

	let room_keys = format!("room_keys/keys/{room}");
	let (table, _) = tables(services, "backupkeyid_backup")?
		.exactly_one()
		.map_err(|_| err!("the keys are not in one table file"))??;

	let original = read(&table)?;
	let middle = u64_from_usize_saturating(original.len() / 2);

	overwrite_at(&table, middle, &[0xFF; 32])?;

	let first = format!("{room_keys}/a?version={version}");
	let (status, body) = call(client, Method::GET, &first, None).await?;

	assert_eq!(status, StatusCode::OK, "the first key still reads: {body}");

	for path in ["room_keys/keys", &room_keys] {
		let path = format!("{path}?version={version}");
		let (status, body) = call(client, Method::DELETE, &path, None).await?;

		assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}: {body}");
	}

	overwrite_at(&table, 0, &original)?;
	assert_keys(client, "room_keys/keys", &version, &keys).await?;

	let unmoved = services
		.key_backups
		.get_etag(user, &version)
		.await?;

	assert_eq!(unmoved, etag, "a failed deletion moves no change tag");

	Ok(())
}

/// Reads a backup's keys at `path` and expects them whole.
///
/// The body is compared exactly, so a key left out or added shows.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%path,
	),
)]
async fn assert_keys(client: &Client<'_>, path: &str, version: &str, keys: &Value) -> Result {
	let path = format!("{path}?version={version}");
	let (status, body) = call(client, Method::GET, &path, None).await?;

	assert_eq!((status, &body), (StatusCode::OK, keys), "{path}");

	Ok(())
}

/// Overwrites a column's table files, so every read that reaches one fails.
fn damage(services: &Services, column: &str) -> Result {
	tables(services, column)?.try_for_each(|table| {
		let (table, size) = table?;

		overwrite_at(&table, 0, &vec![0xFF; size])
	})
}

async fn call(
	client: &Client<'_>,
	method: Method,
	path: &str,
	body: Option<&Value>,
) -> Result<(StatusCode, Value)> {
	let request = client
		.services
		.client
		.clients
		.default
		.request(method, client.url(path))
		.bearer_auth(client.token);

	let request = match body {
		| Some(body) => request.json(body),
		| None => request,
	};

	let response = request.send().await?;
	let status = response.status();
	let body = response.json().await?;

	Ok((status, body))
}

fn assert_not_found(status: StatusCode, body: &Value) {
	assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
	assert_eq!(body["errcode"], "M_NOT_FOUND", "{body}");
}

fn algorithm() -> Raw<BackupAlgorithm> {
	let json = json!({
		"algorithm": "m.megolm_backup.v1.curve25519-aes-sha2",
		"auth_data": {
			"public_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
			"signatures": {}
		}
	})
	.to_string();

	Raw::from_json_string(json).expect("valid backup algorithm JSON")
}

fn key_data() -> Value {
	json!({
		"first_message_index": 0,
		"forwarded_count": 0,
		"is_verified": true,
		"session_data": {
			"ciphertext": "ciphertext",
			"ephemeral": "ephemeral",
			"mac": "mac"
		}
	})
}
