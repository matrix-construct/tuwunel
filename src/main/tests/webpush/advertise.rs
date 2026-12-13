//! Tests that the capability and `/versions` advertise Web Push exactly while
//! the server holds a usable VAPID key.
//!
//! Every boot shares one database and runs in a child process, since a
//! database closed by a process stays locked to it.

use std::{
	env::{current_exe, var},
	fs::remove_dir_all,
	path::{Path, PathBuf},
	process::Command,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use serde_json::json;
use tuwunel::Args;
use tuwunel_core::{Err, Result};
use tuwunel_service::Services;

use super::{
	client::{Client, accepted, register},
	fixture::boot_at,
};

pub(super) const PHASE_ENV: &str = "WEBPUSH_TEST_PHASE";

const DATABASE_ENV: &str = "WEBPUSH_TEST_DATABASE";

const QUIET: [&str; 1] = ["logging.enable=false"];

const TOKEN: &str = "webpush-advertise-alice-token-0001";

/// The `global` key holding the server's VAPID key.
const KEY: &[u8] = b"vapid_secret_key";

/// The application server's private key in RFC 8291 Appendix A.
const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";

/// The public key of [`AS_PRIVATE`].
const AS_PUBLIC: &str =
	"BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";

/// A generated key is advertised, a stored key is advertised unchanged across
/// restarts, and an unusable key advertises nothing and is kept.
///
/// The phases run in order on one database, each child booting on the key the
/// one before it stored.
pub(super) fn advertisement() -> Result {
	let database = Args::test_database_path("webpush-advertise");
	let outcome = ["generated", "seeded", "restarted", "spoiled"]
		.into_iter()
		.try_for_each(|phase| run_child(&database, phase));

	remove_dir_all(database).ok();

	outcome
}

fn run_child(database: &Path, phase: &str) -> Result {
	let output = Command::new(current_exe()?)
		.env(DATABASE_ENV, database)
		.env(PHASE_ENV, phase)
		.output()?;

	if !output.status.success() {
		let stdout = String::from_utf8_lossy(&output.stdout);
		let stderr = String::from_utf8_lossy(&output.stderr);

		return Err!(
			"Web Push {phase} child failed with {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
			output.status,
		);
	}

	Ok(())
}

pub(super) fn phase(name: &str) -> Result {
	let database = var(DATABASE_ENV).expect("the Web Push child database is set");
	let database = PathBuf::from(database);

	match name {
		| "generated" => boot_at(&database, &["fresh"], QUIET, generated),
		| "seeded" => boot_at(&database, &[], QUIET, seeded),
		| "restarted" => boot_at(&database, &[], QUIET, restarted),
		| "spoiled" => boot_at(&database, &[], QUIET, spoiled),
		| _ => Err!("unknown Web Push phase: {name}"),
	}
}

/// A first boot generates a key and advertises it.
///
/// It then stores the RFC's key in its place for the boots that follow.
async fn generated(services: &Services, base: &str) -> Result {
	register(services, "webpushadvertise", TOKEN).await?;

	let vapid = services.pusher.vapid_public_key();

	assert!(vapid.is_some(), "a first boot generates a key");
	advertises(services, base, vapid).await?;

	store(services, &decode(AS_PRIVATE))
}

async fn seeded(services: &Services, base: &str) -> Result {
	holds(services, base, Some(AS_PUBLIC), &decode(AS_PRIVATE)).await
}

async fn restarted(services: &Services, base: &str) -> Result {
	seeded(services, base).await?;

	store(services, &[0; 32])
}

async fn spoiled(services: &Services, base: &str) -> Result {
	holds(services, base, None, &[0; 32]).await
}

/// Checks a boot advertises `vapid` and leaves the stored key as it found it.
///
/// A boot never rewrites a stored key, usable or not, since a new key would
/// orphan every subscription.
#[tracing::instrument(level = "debug", skip_all)]
async fn holds(services: &Services, base: &str, vapid: Option<&str>, stored: &[u8]) -> Result {
	advertises(services, base, vapid).await?;

	let key = services.db["global"].get_blocking(KEY)?;

	assert_eq!(&*key, stored, "the stored key is unchanged");

	Ok(())
}

/// Checks the capability carries `vapid` and `/versions` names the feature
/// while there is a key, and that neither appears without one.
///
/// The stable capability name waits for the proposal to merge.
#[tracing::instrument(level = "debug", skip_all)]
async fn advertises(services: &Services, base: &str, vapid: Option<&str>) -> Result {
	let alice = Client { services, base, token: TOKEN };
	let versions = alice.client_url("", "versions");
	let versions = accepted(alice.get_url(&versions).await?).await?;
	let capabilities = alice.get("capabilities").await?;
	let capabilities = &capabilities["capabilities"];
	let features = &versions["unstable_features"];
	let capability = vapid.map(|vapid| json!({ "enabled": true, "vapid": vapid }));
	let flag = vapid.map(|_| json!(true));

	assert_ne!(capabilities.get("m.room_versions"), None, "{capabilities}");
	assert_ne!(features.get("org.matrix.simplified_msc3575"), None, "{features}");
	assert_eq!(capabilities.get("org.matrix.msc4174.webpush"), capability.as_ref());
	assert_eq!(capabilities.get("m.webpush"), None, "{capabilities}");
	assert_eq!(features.get("org.matrix.msc4174"), flag.as_ref());

	Ok(())
}

fn store(services: &Services, key: &[u8]) -> Result {
	services.db["global"].insert(KEY, key);
	services.db.engine.sync()
}

fn decode(key: &str) -> Vec<u8> { b64.decode(key).expect("an RFC key is base64url") }
