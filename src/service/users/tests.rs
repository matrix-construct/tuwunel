mod cross_signing;
mod login_token;
mod one_time_keys;

use std::time::Duration;

use futures::{future::join, pin_mut, poll};
use http::Request as HttpRequest;
use ruma::{
	DeviceId, UserId,
	api::{
		IncomingRequestExt,
		client::{
			filter::FilterDefinition,
			sync::sync_events::v3::{Filter, Request as SyncRequest},
		},
		error::ErrorKind,
	},
	device_id,
	encryption::CrossSigningKey,
	events::invite_permission_config::InvitePermission,
	serde::{Base64, Raw, base64::Standard},
	signatures::{Ed25519KeyPair, KeyPair, to_canonical_json_string_for_signing},
	user_id,
};
use serde_json::{Value, from_value, json};
use tokio::{sync::Notify, time::sleep};
use tuwunel_core::{Config, Result, config::Figment, utils::to_canonical_object};
use tuwunel_database::{Cbor, Deserialized, Json, serialize_key};

use super::{BrowserSession, NewDevice, PASSWORD_SENTINEL, Service, device::DeviceLock};
use crate::{
	sync::{Connection, into_connection_key},
	test_utils::{amend, create_devices, fixture, released_after, released_by},
};

type SignedUpload = [Option<Raw<CrossSigningKey>>; 3];

const OLD_PASSWORD: &str = "old password";
const NEW_PASSWORD: &str = "new password";

#[tokio::test]
async fn deactivation_before_password_change_rejects_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@deactivation-first:localhost");

	users
		.create(user_id, Some(OLD_PASSWORD), None)
		.await?;

	let password_guard = users.changing_password.lock(user_id).await;
	let password_clear = users.set_password(user_id, None);
	let password_change = users.set_password_if_active(user_id, Some(NEW_PASSWORD));

	pin_mut!(password_clear);
	pin_mut!(password_change);
	assert!(poll!(password_clear.as_mut()).is_pending());
	assert!(poll!(password_change.as_mut()).is_pending());

	drop(password_guard);

	password_clear.await?;
	assert!(password_change.await.is_err());
	assert!(users.is_deactivated(user_id).await?);

	Ok(())
}

#[tokio::test]
async fn password_change_before_deactivation_leaves_disabled() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@password-first:localhost");

	users
		.create(user_id, Some(OLD_PASSWORD), None)
		.await?;

	let checked = Notify::new();
	let release = Notify::new();
	let after_check = async {
		checked.notify_one();
		release.notified().await;
	};

	let password_change =
		users.set_password_if_active_after(user_id, Some(NEW_PASSWORD), after_check);

	let deactivate = async {
		checked.notified().await;

		let password_clear = users.set_password(user_id, None);

		pin_mut!(password_clear);
		assert!(poll!(password_clear.as_mut()).is_pending());
		release.notify_one();

		password_clear.await
	};

	let (password_change, password_clear) = join(password_change, deactivate).await;

	password_change?;
	password_clear?;
	assert!(users.is_deactivated(user_id).await?);

	Ok(())
}

#[tokio::test]
async fn password_locks_are_independent_and_cancel_safe() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_a = user_id!("@password-lock-a:localhost");
	let user_b = user_id!("@password-lock-b:localhost");

	users
		.create(user_a, Some(OLD_PASSWORD), None)
		.await?;

	users
		.create(user_b, Some(OLD_PASSWORD), None)
		.await?;

	let password_guard = users.changing_password.lock(user_a).await;

	// owned pin: drop(queued) cancels it
	let mut queued = Box::pin(users.set_password_if_active(user_a, Some(NEW_PASSWORD)));

	assert!(poll!(queued.as_mut()).is_pending());
	drop(queued);

	users
		.set_password_if_active(user_b, Some(NEW_PASSWORD))
		.await?;

	drop(password_guard);

	users
		.set_password_if_active(user_a, Some(NEW_PASSWORD))
		.await?;

	Ok(())
}

#[tokio::test]
async fn rejected_password_change_releases_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@password-origin:localhost");

	users
		.create(user_id, Some(PASSWORD_SENTINEL), Some("ldap"))
		.await?;

	assert!(
		users
			.set_password_if_active(user_id, Some(NEW_PASSWORD))
			.await
			.is_err()
	);

	users.set_password(user_id, None).await?;
	assert!(users.is_deactivated(user_id).await?);

	Ok(())
}

/// The no-password marker is refused as a password somebody chose.
///
/// A password-origin account is not created with it, and neither password
/// change stores it over a password. An account of another origin still starts
/// on it.
#[tokio::test]
async fn the_sentinel_is_refused_as_a_chosen_password() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let absent = user_id!("@sentinel-chosen:localhost");
	let provider = user_id!("@sentinel-provider:localhost");
	let user_id = user_id!("@sentinel-change:localhost");
	let sentinel = Some(PASSWORD_SENTINEL);

	users
		.create(user_id, Some(OLD_PASSWORD), None)
		.await?;

	users
		.create(provider, sentinel, Some("sso"))
		.await?;

	let hash = users.password_hash(user_id).await?;
	let created = users.create(absent, sentinel, None).await;
	let set = users.set_password(user_id, sentinel).await;
	let changed = users
		.set_password_if_active(user_id, sentinel)
		.await;

	for refused in [created, set, changed] {
		let error = refused.expect_err("the sentinel must be refused");

		assert_eq!(error.kind(), ErrorKind::WeakPassword);
	}

	assert!(!users.exists(absent).await, "the refused creation leaves no account");
	assert!(users.origin(absent).await.is_err(), "nor its origin");
	assert_eq!(users.password_hash(user_id).await?, hash, "the password stays");
	assert_eq!(users.password_hash(provider).await?, PASSWORD_SENTINEL);

	Ok(())
}

/// A password that a person chooses has a minimum length, in characters.
///
/// The reserved marker still gets its own refusal. The service stores a shorter
/// password all the same, since administrators and bridges set theirs this way.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_chosen_password_has_a_minimum_length() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@short-password:localhost");
	let refusal = |password| {
		let error = users
			.check_chosen_password(password)
			.expect_err("the password must be refused");

		assert_eq!(error.kind(), ErrorKind::WeakPassword);
		error.sanitized_message()
	};

	for short in ["", "seven77", "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"] {
		let message = refusal(short);

		assert!(message.contains("at least 8 characters"), "{short:?}: {message}");
	}

	let reserved = refusal(PASSWORD_SENTINEL);

	assert!(reserved.contains("reserved"), "{reserved}");

	for long in ["eight888", "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"] {
		users.check_chosen_password(long)?;
	}

	users.create(user_id, Some("abc"), None).await?;
	users.set_password(user_id, Some("abcd")).await?;
	users
		.set_password_if_active(user_id, Some("abcde"))
		.await?;

	Ok(())
}

/// Each new filter gets an ID of its own, which `/sync` reads as a filter ID.
///
/// The IDs are all digits, which `/sync` must still take for a stored filter's
/// ID rather than for a JSON definition.
#[tokio::test]
async fn filter_ids_never_replace_a_filter() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let filters: [FilterDefinition; 2] = [
		from_value(json!({"room": {"timeline": {"limit": 1}}}))?,
		from_value(json!({"room": {"timeline": {"limit": 2}}}))?,
	];

	let ids = filters
		.each_ref()
		.map(|filter| users.create_filter(alice, filter));

	assert_ne!(ids[0], ids[1]);

	for (id, filter) in ids.iter().zip(&filters) {
		let stored = users.get_filter(alice, id).await?;

		assert!(id.len() > 4, "{id} differs from every four-character ID");
		assert_eq!(stored.room.timeline.limit, filter.room.timeline.limit);
		assert!(sync_reads_filter_id(id)?, "{id}");
	}

	// Past the padding an ID is a valid JSON number, still read as an ID.
	assert!(sync_reads_filter_id("12345")?);

	Ok(())
}

/// Reports whether `/sync` reads `id` as the ID of a stored filter.
fn sync_reads_filter_id(id: &str) -> Result<bool> {
	let query = HttpRequest::builder()
		.uri(format!("/_matrix/client/v3/sync?filter={id}"))
		.body(b"".as_slice())?;

	let sync =
		SyncRequest::try_from_http_request(query, &[]).expect("a sync request naming the filter");

	Ok(matches!(sync.filter, Some(Filter::FilterId(parsed)) if parsed == id))
}

#[tokio::test]
async fn signature_merge_waits_for_the_key_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (users, keyid_key) = (&services.users, &services.db["keyid_key"]);
	let user_id = user_id!("@signing:localhost");
	let device_id = device_id!("SIGNER");
	let signing_key_id = "ed25519:SIGNER";

	create_devices(users, user_id, &[device_id]).await?;

	let signer = key_pair("SIGNER");
	let root_key = public_key(&key_pair("ROOT"));
	let root_row = (user_id, root_key.as_str());
	let root = cross_signing_key(user_id, "master", &root_key);
	let device = json!({"user_id": user_id, "device_id": device_id,
		"keys": {signing_key_id: public_key(&signer)}});

	keyid_key.put(root_row, Json(&root));
	keyid_key.put((user_id, device_id), Json(device));
	services.db["userid_masterkeyid"].insert(user_id, serialize_key(root_row)?);

	let canonical = to_canonical_json_string_for_signing(&to_canonical_object(&root)?)?;
	let signature = signer.sign(canonical.as_bytes()).base64();
	let signatures = [(signing_key_id.to_owned(), signature.clone())].into();
	let other = user_id!("@other:localhost");
	let other_signature = json!({other: {"ed25519:OTHER": "other signature"}});
	let signed_root = signed_cross_signing_key(user_id, "master", &root_key, &other_signature);
	let row_lock = lock_key_row(users, root_row).await;
	let merged_meanwhile = async { keyid_key.put(root_row, Json(&signed_root)) };
	let merge = users.sign_key(user_id, &root_key, signatures, user_id);

	released_after(row_lock, merged_meanwhile, merge).await?;

	let stored: Value = keyid_key.qry(&root_row).await.deserialized()?;

	assert_eq!(stored["signatures"][user_id.as_str()][signing_key_id], signature);
	assert_eq!(stored["signatures"][other.as_str()]["ed25519:OTHER"], "other signature");

	Ok(())
}

/// A cross-signing pointer naming a missing key row reads as damage.
///
/// The cross-signing upload skips authentication for a user without keys, so
/// only an absent pointer may read as no key.
#[tokio::test]
async fn dangling_signing_key_pointer_is_not_absent() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let (users, db) = (&fixture.services.users, &fixture.services.db);
	let user_id = user_id!("@signing:localhost");
	let row = serialize_key((user_id, "MISSING"))?;
	let all = |_: &UserId| true;
	let absent = users.get_master_key(user_id, &all).await;

	assert!(absent.is_err_and(|error| error.is_missing()), "no pointer is absent");

	for pointers in ["userid_masterkeyid", "userid_selfsigningkeyid", "userid_usersigningkeyid"] {
		db[pointers].insert(user_id, &row);
	}

	let root = users.get_master_key(user_id, &all).await;
	let user_signing = users.get_user_signing_key(user_id).await;
	let self_signing = users.get_self_signing_key(user_id, &all).await;

	for (key, usage) in [(root, "root"), (self_signing, "self"), (user_signing, "user")] {
		assert!(key.is_err_and(|error| !error.is_missing()), "{usage} pointer is damage");
	}

	Ok(())
}

#[tokio::test]
async fn device_key_upload_holds_the_device_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (users, keyid_key) = (&services.users, &services.db["keyid_key"]);
	let user_id = user_id!("@device-keys:localhost");
	let (device_id, removed_id) = (device_id!("UPLOADER"), device_id!("REMOVED"));
	let unsigned = |device_id| {
		json!({"user_id": user_id, "device_id": device_id, "algorithms": [], "keys": {},
			"signatures": {}})
	};

	let keys = |device_id| from_value(unsigned(device_id));

	create_devices(users, user_id, &[device_id, removed_id]).await?;

	let device_lock = users.lock_device(user_id, device_id).await;

	released_by(device_lock, users.add_device_keys(user_id, device_id, &keys(device_id)?))
		.await?;

	assert!(keyid_key.contains(&(user_id, device_id)).await);

	let device_lock = users.lock_device(user_id, removed_id).await;
	let removed_meanwhile =
		async { services.db["userdeviceid_metadata"].del((user_id, removed_id)) };

	let removed_keys = keys(removed_id)?;
	let upload = users.add_device_keys(user_id, removed_id, &removed_keys);

	released_after(device_lock, removed_meanwhile, upload).await?;

	assert!(!keyid_key.contains(&(user_id, removed_id)).await);

	let signed = |signatures| {
		let mut keys = unsigned(device_id);

		keys["signatures"] = json!({user_id: signatures});
		keys
	};

	let gained = signed(json!({"ed25519:SELF": "cross-signing signature"}));
	let again = signed(json!({"ed25519:UPLOADER": "its own"}));
	let both =
		signed(json!({"ed25519:SELF": "cross-signing signature", "ed25519:UPLOADER": "its own"}));

	let device_lock = users.lock_device(user_id, device_id).await;
	let signed_meanwhile = async { keyid_key.put((user_id, device_id), Json(&gained)) };
	let again = from_value(again)?;
	let upload = users.add_device_keys(user_id, device_id, &again);

	released_after(device_lock, signed_meanwhile, upload).await?;

	let stored: Value = keyid_key
		.qry(&(user_id, device_id))
		.await
		.deserialized()?;

	assert_eq!(stored, both, "a signature merged while the upload waited is lost");

	Ok(())
}

/// A device ID collision rejects the entire cross-signing upload.
///
/// The device's keys and the user's pointers stay as they were. Keys that name
/// no device are stored, however often they are uploaded. A device created
/// under a key's ID while the upload waits for that key's row collides too.
#[tokio::test]
async fn a_cross_signing_key_naming_a_device_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (users, keyid_key) = (&services.users, &services.db["keyid_key"]);
	let user_id = user_id!("@key-id-in-use:localhost");
	let upload = async |pairs: &[Ed25519KeyPair; 3]| {
		let [root, self_signing, user_signing] = signed_upload(user_id, pairs)?;

		users
			.add_cross_signing_keys(user_id, &root, &self_signing, &user_signing, false)
			.await
	};

	let assert_refused = |result: Result, reason: &str| {
		let error = result.expect_err(reason);

		assert_eq!(error.kind(), ErrorKind::Forbidden, "{reason}");
	};

	let pairs = ["ROOT", "SELF", "USER"].map(key_pair);
	let taken = pairs.each_ref().map(public_key);
	let [root, device_id, user_signing] = &taken;
	let row = (user_id, device_id);
	let device_id: &DeviceId = device_id.as_str().into();
	let device_keys =
		from_value(json!({"user_id": user_id, "device_id": device_id, "keys": {}}))?;

	create_devices(users, user_id, &[device_id]).await?;
	users
		.add_device_keys(user_id, device_id, &device_keys)
		.await?;

	let before = keyid_key.qry(&row).await?.to_vec();

	assert_refused(upload(&pairs).await, "a key names a device");
	assert_eq!(*keyid_key.qry(&row).await?, *before, "the device's keys changed");

	let pointed_at = async |key_id| {
		users
			.is_cross_signing_key_id(user_id, key_id)
			.await
	};

	for key_id in &taken {
		assert!(!pointed_at(key_id).await?, "{key_id} was pointed at");
	}

	for key_id in [root, user_signing] {
		assert!(!keyid_key.contains(&(user_id, key_id)).await, "{key_id} was stored");
	}

	let pairs = ["ROOT2", "SELF2", "USER2"].map(key_pair);
	let free = pairs.each_ref().map(public_key);

	for _ in 0..2 {
		upload(&pairs).await?;

		for key_id in &free {
			assert!(pointed_at(key_id).await?, "{key_id} was not stored");
		}
	}

	let raced = ["ROOT3", "SELF3", "USER3"].map(key_pair);
	let raced_id = &public_key(&raced[0]);
	let row_lock = lock_key_row(users, (user_id, raced_id)).await;
	let created_meanwhile =
		async { services.db["userdeviceid_metadata"].put((user_id, raced_id), Json(json!({}))) };

	let result = released_after(row_lock, created_meanwhile, upload(&raced)).await;

	assert_refused(result, "a key names a device created meanwhile");

	Ok(())
}

fn signed_upload(
	user_id: &UserId,
	[root, self_signing, user_signing]: &[Ed25519KeyPair; 3],
) -> Result<SignedUpload> {
	let signed = |usage, pair| {
		let key = cross_signing_key(user_id, usage, &public_key(pair));

		signed_by(root, user_id, key)
	};

	let keys = [
		cross_signing_key(user_id, "master", &public_key(root)),
		signed("self_signing", self_signing)?,
		signed("user_signing", user_signing)?,
	];

	let upload = keys.map(|key| Some(Raw::from_json_value(&key)));

	Ok(upload)
}

fn signed_by(signer: &Ed25519KeyPair, user_id: &UserId, mut key: Value) -> Result<Value> {
	let canonical = to_canonical_json_string_for_signing(&to_canonical_object(&key)?)?;
	let signature = signer.sign(canonical.as_bytes()).base64();
	let key_id = format!("ed25519:{}", public_key(signer));

	key["signatures"] = json!({user_id: {key_id: signature}});

	Ok(key)
}

#[tokio::test]
async fn cross_signing_upload_waits_for_its_key_rows() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (users, keyid_key) = (&services.users, &services.db["keyid_key"]);
	let user_id = user_id!("@cross-signing:localhost");
	let pairs = ["ROOT", "SELF", "USER"].map(key_pair);
	let key_ids = pairs.each_ref().map(public_key);
	let [_, self_key, _] = &key_ids;
	let [root, self_signing, user_signing] = signed_upload(user_id, &pairs)?;

	users.create(user_id, None, None).await?;

	let row_lock = lock_key_row(users, (user_id, self_key)).await;
	let unwritten_meanwhile = async {
		for key_id in &key_ids {
			assert!(!keyid_key.contains(&(user_id, key_id)).await);
			assert_eq!(
				users
					.is_cross_signing_key_id(user_id, key_id)
					.await
					.ok(),
				Some(false)
			);
		}
	};

	let upload =
		users.add_cross_signing_keys(user_id, &root, &self_signing, &user_signing, false);

	released_after(row_lock, unwritten_meanwhile, upload).await?;

	for key_id in &key_ids {
		assert!(keyid_key.contains(&(user_id, key_id)).await);
		assert!(
			users
				.is_cross_signing_key_id(user_id, key_id)
				.await?
		);
	}

	Ok(())
}

#[tokio::test]
async fn remote_master_key_keeps_our_signatures() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (users, keyid_key) = (&services.users, &services.db["keyid_key"]);
	let user_id = user_id!("@remote:example.org");
	let (ours, other) = (user_id!("@ours:localhost"), user_id!("@other:localhost"));
	let root_key = public_key(&key_pair("REMOTE"));
	let root_row = (user_id, root_key.as_str());
	let root = |signatures| signed_cross_signing_key(user_id, "master", &root_key, &signatures);

	keyid_key.put(root_row, Json(root(json!({ours: {"ed25519:OURS": "ours"}}))));

	let remote = from_value(root(json!({user_id: {"ed25519:REMOTE": "theirs"}})))?;
	let row_lock = lock_key_row(users, root_row).await;

	let signed_meanwhile = async {
		let signatures = json!({ours: {"ed25519:OURS": "ours"},
			other: {"ed25519:OTHER": "other"}, user_id: {"ed25519:OLD": "old"}});

		keyid_key.put(root_row, Json(root(signatures)));
	};

	let store = users.store_remote_master_key(user_id, &remote);

	released_after(row_lock, signed_meanwhile, store).await?;

	let stored: Value = keyid_key.qry(&root_row).await.deserialized()?;
	let expected = [
		(user_id, "ed25519:REMOTE", "theirs"),
		(user_id, "ed25519:OLD", "old"),
		(ours, "ed25519:OURS", "ours"),
		(other, "ed25519:OTHER", "other"),
	];

	for (signer, key_id, signature) in expected {
		assert_eq!(stored["signatures"][signer.as_str()][key_id], signature);
	}

	assert!(
		users
			.is_cross_signing_key_id(user_id, &root_key)
			.await?
	);

	let update = async |key: &Value| -> Result<Value> {
		users
			.add_cross_signing_keys(
				user_id,
				&Some(Raw::from_json_value(key)),
				&None,
				&None,
				false,
			)
			.await?;

		keyid_key.qry(&root_row).await.deserialized()
	};

	// An update the other server pushes carries none of ours either.
	let same = root(json!({user_id: {"ed25519:REMOTE": "theirs"}}));

	assert_eq!(update(&same).await?, stored, "an update of the same key lost signatures");

	let corrected = root(json!({user_id: {"ed25519:REMOTE": "corrected"},
		ours: {"ed25519:OURS": "unchecked"}}));

	let mut expected = stored.clone();

	expected["signatures"][user_id.as_str()]["ed25519:REMOTE"] = json!("corrected");

	assert_eq!(update(&corrected).await?, expected, "the owner's signature, and ours");

	let mut changed = root(json!({user_id: {"ed25519:REMOTE": "new"}}));

	changed["added"] = json!("covered by signatures");

	assert_eq!(update(&changed).await?, changed, "void signatures kept, or a field lost");

	Ok(())
}

#[tokio::test]
async fn device_removal_keeps_its_connections() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (users, sync) = (&services.users, &services.sync);
	let user_id = user_id!("@conn:localhost");
	let device_id = device_id!("D");
	let key = into_connection_key(user_id, Some(device_id), Some("room-list"));
	let next_batch = 42;

	create_devices(users, user_id, &[device_id]).await?;

	let conn = sync.load_or_init_connection(&key).await?;

	conn.lock().await.next_batch = next_batch;
	sync.store_connection(&key, &conn, &*conn.lock().await)
		.await?;

	users.remove_device(user_id, device_id).await;

	assert!(sync.is_connection_stored(&key).await);

	let new_device = NewDevice {
		device_id: Some(device_id),
		..Default::default()
	};

	users.create_device(user_id, new_device).await?;

	let resumed = sync.load_or_init_connection(&key).await?;

	assert_eq!(resumed.lock().await.next_batch, next_batch);

	let Cbor(stored): Cbor<Connection> = services.db["userdeviceconnid_conn"]
		.qry(&key)
		.await
		.deserialized()?;

	assert_eq!(stored.next_batch, next_batch);

	Ok(())
}

#[tokio::test]
async fn browser_session_lasts_until_ended() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let owner = user_id!("@session-owner:localhost");
	let other = user_id!("@session-other:localhost");
	let session = users
		.mint_browser_session(owner)
		.expect("sessions are on by default");

	assert_eq!(session.lifetime.as_secs(), 60 * 60 * 24 * 30);
	assert_eq!(users.find_browser_session(&session.token).await, Some(owner));

	let forged = session
		.token
		.replace(owner.as_str(), other.as_str());

	let unknown = format!("{}.{owner}", "x".repeat(32));

	for token in ["", "garbled", "short.@session-owner:localhost", &forged, &unknown] {
		assert_eq!(users.find_browser_session(token).await, None, "{token}");
	}

	users.end_browser_session(&session.token, other);
	assert_eq!(users.find_browser_session(&session.token).await, Some(owner));

	users
		.create(other, Some(OLD_PASSWORD), None)
		.await?;

	let replacement = sign_in(users, other, Some(&session.token))
		.await?
		.expect("replacement session");

	let replaced = users.find_browser_session(&session.token).await;
	let found = users
		.find_browser_session(&replacement.token)
		.await;

	assert_eq!((replaced, found), (None, Some(other)));

	users.end_browser_session(&replacement.token, other);

	let ended = users
		.find_browser_session(&replacement.token)
		.await;

	assert_eq!(ended, None);

	Ok(())
}

/// Signs a user in with the password hash the account holds now.
async fn sign_in(
	users: &Service,
	user_id: &UserId,
	replaces: Option<&str>,
) -> Result<Option<BrowserSession>> {
	let hash = users.password_hash(user_id).await?;

	Ok(users
		.create_browser_session(user_id, Some(&hash), replaces)
		.await)
}

#[tokio::test]
async fn ending_sessions_spares_a_longer_user_id() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let short = user_id!("@session:localhost");
	let long = user_id!("@session:localhost.example");
	let create = |user_id| {
		users
			.mint_browser_session(user_id)
			.expect("sessions are on by default")
	};

	let (first, second, kept) = (create(short), create(short), create(long));

	users.end_browser_sessions(short).await?;

	assert_eq!(users.find_browser_session(&first.token).await, None);
	assert_eq!(users.find_browser_session(&second.token).await, None);
	assert_eq!(users.find_browser_session(&kept.token).await, Some(long));

	users
		.set_password(long, Some(NEW_PASSWORD))
		.await?;

	assert_eq!(users.find_browser_session(&kept.token).await, None);

	Ok(())
}

#[tokio::test]
async fn browser_session_expires_and_turns_off() -> Result {
	let config = Figment::new().merge(("authentication.oidc.browser_session_ttl", 1));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let owner = user_id!("@session-expiry:localhost");
	let session = users
		.mint_browser_session(owner)
		.expect("a one second session");

	assert_eq!(users.find_browser_session(&session.token).await, Some(owner));

	sleep(Duration::from_millis(1100)).await;
	assert_eq!(users.find_browser_session(&session.token).await, None);

	amend(&fixture.services, without_sessions)?;

	assert!(users.mint_browser_session(owner).is_none());

	Ok(())
}

#[tokio::test]
async fn browser_session_waits_out_a_password_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let owner = user_id!("@session-reset:localhost");

	users
		.create(owner, Some(OLD_PASSWORD), None)
		.await?;

	let verified = users.password_hash(owner).await?;
	let password_guard = users.changing_password.lock(owner).await;
	let signing_in = users.create_browser_session(owner, Some(&verified), None);

	pin_mut!(signing_in);
	assert!(poll!(signing_in.as_mut()).is_pending());

	users
		.set_password_locked(owner, Some(NEW_PASSWORD))
		.await?;

	drop(password_guard);

	assert!(signing_in.await.is_none(), "a session outlived the password it verified");

	let session = sign_in(users, owner, None)
		.await?
		.expect("the current password starts a session");

	assert_eq!(users.find_browser_session(&session.token).await, Some(owner));

	Ok(())
}

/// A bad entry drops out of an ignore list and the rest stay in force.
///
/// Each list is stored as a client's would be. The bad key is one that Element
/// Web and Cinny accept, and a cleared list or one that is no map ignores nobody.
#[tokio::test]
async fn a_bad_ignore_entry_drops_out_alone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user = user_id!("@ignorer:localhost");
	let good = user_id!("@good:example.org");
	let kind = "m.ignored_user_list";
	let unset = services.users.try_ignored_users(user).await?;

	assert!(unset.is_none(), "a list never set: {unset:?}");

	let lists: [(Value, &[&UserId]); 5] = [
		(json!({}), &[]),
		(json!({"ignored_users": []}), &[]),
		(json!({"ignored_users": {"@good:example.org": null}}), &[good]),
		(json!({"ignored_users": {"@good:example.org": {}}}), &[good]),
		(
			json!({"ignored_users": {"@good:example.org": {}, "@typo:example.org,": {}}}),
			&[good],
		),
	];

	for (content, expected) in lists {
		let event = json!({"type": kind, "content": content});

		services
			.account_data
			.update(None, user, kind.into(), &event)
			.await?;

		let ignored = services
			.users
			.try_ignored_users(user)
			.await
			.map_err(|error| error.to_string())
			.map(|list| list.map(|list| list.ignored_users.into_keys().collect::<Vec<_>>()));

		let expected = expected
			.iter()
			.copied()
			.map(ToOwned::to_owned)
			.collect();

		assert_eq!(ignored, Ok(Some(expected)), "{event}");
	}

	let permission = services.users.invite_permission(good, user).await;

	assert_eq!(permission, InvitePermission::Ignore, "an invite past the bad entry");

	Ok(())
}

fn without_sessions(mut config: Config) -> Config {
	config.authentication.oidc.browser_session_ttl = 0;
	config
}

fn key_pair(version: &str) -> Ed25519KeyPair {
	Ed25519KeyPair::from_der(&Ed25519KeyPair::generate(), version.into())
		.expect("generated key pair should parse")
}

fn public_key(key_pair: &Ed25519KeyPair) -> String {
	Base64::<Standard, _>::new(key_pair.public_key()).encode()
}

fn cross_signing_key(user_id: &UserId, usage: &str, key_id: &str) -> Value {
	signed_cross_signing_key(user_id, usage, key_id, &json!({}))
}

fn signed_cross_signing_key(
	user_id: &UserId,
	usage: &str,
	key_id: &str,
	signatures: &Value,
) -> Value {
	json!({"user_id": user_id, "usage": [usage],
		"keys": {format!("ed25519:{key_id}"): key_id}, "signatures": signatures})
}

async fn lock_key_row(users: &Service, (user_id, key_id): (&UserId, &str)) -> DeviceLock {
	// Key rows share the device lock, keyed by key ID.
	users.lock_device(user_id, key_id.into()).await
}
