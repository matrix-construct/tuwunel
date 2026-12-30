//! What a protected account's cross-signing keys still accept.
//!
//! The accounts are protected by `encryption.cross_signing_protected_users`. The
//! uploads are valid in themselves, so that only the protection refuses them.

use ruma::{
	UserId,
	api::error::ErrorKind::{Forbidden, Unknown},
	signatures::Ed25519KeyPair,
	user_id,
};
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Deserialized, Json, serialize_key};

use super::{POINTERS, Upload, edited, store};
use crate::{
	Services,
	test_utils::{Fixture, fixture, released_after},
	users::tests::{cross_signing_key, key_pair, public_key, signed_by},
};

type Pointers = [Option<Vec<u8>>; 3];
type Rows = [Option<(Vec<u8>, Vec<u8>)>; 3];

/// An upload that would change a stored key of a protected account is refused
/// whole and changes nothing.
///
/// Neither a valid signature by the root key nor the same public key makes a
/// change acceptable.
#[tokio::test]
async fn a_protected_account_keeps_its_keys() -> Result {
	let user_id = user_id!("@protected:localhost");
	let Some(fixture) = protecting(user_id).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let root = key_pair("ROOT");
	let [root_key, self_signing, user_signing] = identity(user_id, &root)?;
	let replacement = identity(user_id, &key_pair("OTHER"))?;
	let new_root = replacement[0].clone();
	let new_self_signing = signed_key(user_id, "self_signing", &root, &key_pair("NEW"))?;
	let new_user_signing = signed_key(user_id, "user_signing", &root, &key_pair("NEW"))?;
	let one_changed = [root_key.clone(), self_signing.clone(), new_user_signing.clone()];
	let root_with_usage = edited(&root_key, "usage", json!(["master", "extra"]));
	let with_usage = edited(&self_signing, "usage", json!(["self_signing", "extra"]));
	let with_usage = signed_by(&root, user_id, edited(&with_usage, "signatures", json!({})))?;
	let root_signed = |by| edited(&root_key, "signatures", by);
	let root_resigned = root_signed(eves("other"));

	store(services, user_id, &[root_signed(eves("stored")), self_signing, user_signing]).await?;

	let before = rows(services, user_id).await;

	assert!(before.iter().all(Option::is_some), "first keys were not stored");

	let refused = [
		("another identity", replacement),
		("another root key", root_only(new_root)),
		("another self-signing key", self_signing_only(new_self_signing)),
		("another user-signing key", [Value::Null, Value::Null, new_user_signing]),
		("a changed key beside stored ones", one_changed),
		("the root key with another usage", root_only(root_with_usage)),
		("the self-signing key with another usage", self_signing_only(with_usage)),
		("another value for a stored signature", root_only(root_resigned)),
	];

	for (case, upload) in refused {
		assert_refused(services, user_id, &upload, &before, case).await;
	}

	Ok(())
}

/// A protected account may set up its keys, one at a time, send them again and
/// have them signed.
///
/// A key of another role with the public key of a stored one would share its
/// row and overwrite it, so it is refused.
#[tokio::test]
async fn a_protected_account_adds_keys_and_signatures() -> Result {
	let user_id = user_id!("@adding:localhost");
	let Some(fixture) = protecting(user_id).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let root = key_pair("ROOT");
	let [root_key, self_signing, user_signing] = identity(user_id, &root)?;
	let root_signed = |by| edited(&root_key, "signatures", by);
	let mallorys = json!({"@mallory:localhost": {"ed25519:M": "added"}});
	let both = edited(&eves("stored"), "@mallory:localhost", json!({"ed25519:M": "added"}));

	store(services, user_id, &root_only(root_signed(eves("stored")))).await?;

	let before = rows(services, user_id).await;
	let twin = signed_key(user_id, "self_signing", &root, &root)?;
	let case = "a self-signing key named as the root key";

	assert_refused(services, user_id, &self_signing_only(twin), &before, case).await;

	store(services, user_id, &[root_key.clone(), self_signing.clone(), Value::Null]).await?;
	store(services, user_id, &[root_signed(mallorys), self_signing, user_signing]).await?;

	let after = rows(services, user_id).await;

	assert!(after.iter().all(Option::is_some), "a key is missing");

	let stored: Value = services
		.users
		.get_master_key(user_id, &|_| true)
		.await?
		.deserialize_as_unchecked()?;

	assert_eq!(stored, root_signed(both), "a signature was lost");

	Ok(())
}

/// The keys compared are those stored when the upload gets its turn.
///
/// An account without keys accepts any, so an answer taken before the lock would
/// let the upload replace an identity stored while it waited.
#[tokio::test]
async fn a_protected_account_is_checked_under_the_lock() -> Result {
	let user_id = user_id!("@waiting:localhost");
	let Some(fixture) = protecting(user_id).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let public_key = public_key(&key_pair("ROOT"));
	let row = (user_id, public_key.as_str());
	let root_key = cross_signing_key(user_id, "master", &public_key);
	let late = identity(user_id, &key_pair("LATE"))?;
	let lock = services.users.replacing_keys.lock(user_id).await;
	let stored_meanwhile = async {
		services.db["keyid_key"].put(row, Json(&root_key));
		services.db["userid_masterkeyid"].insert(user_id, serialize_key(row).expect("row"));
	};

	let error = released_after(lock, stored_meanwhile, store(services, user_id, &late))
		.await
		.expect_err("another identity was stored meanwhile");

	assert_eq!(error.kind(), Forbidden, "{error}");

	let stored: Value = services.db["keyid_key"]
		.qry(&row)
		.await
		.deserialized()?;

	assert_eq!(stored, root_key);

	let rows = rows(services, user_id).await;

	assert_eq!(rows.iter().flatten().count(), 1, "a late key was stored");

	Ok(())
}

/// A pointer whose key is lost is damage, never an account without that key.
///
/// An account without keys accepts any, so a lost key read as none would let a
/// new identity in.
#[tokio::test]
async fn a_protected_account_with_a_lost_key_accepts_none() -> Result {
	let user_id = user_id!("@damaged:localhost");
	let Some(fixture) = protecting(user_id).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let root = key_pair("ROOT");
	let keys = identity(user_id, &root)?;

	store(services, user_id, &keys).await?;
	services.db["keyid_key"].del((user_id, public_key(&root)));

	let before = pointers(services, user_id).await;

	for upload in [keys, identity(user_id, &key_pair("OTHER"))?] {
		let error = store(services, user_id, &upload)
			.await
			.expect_err("the stored root key is lost");

		assert_eq!(error.kind(), Unknown, "{error}");
		assert_eq!(pointers(services, user_id).await, before);
	}

	Ok(())
}

/// No reset is approved for a protected account, and none is recorded.
///
/// The second account is not protected, and gets its approval.
#[tokio::test]
async fn a_protected_account_gets_no_reset_approval() -> Result {
	let user_id = user_id!("@unapproved:localhost");
	let other = user_id!("@approved:localhost");
	let Some(fixture) = protecting(user_id).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let error = users
		.allow_cross_signing_replacement(user_id)
		.expect_err("the account is protected");

	assert_eq!(error.kind(), Forbidden, "{error}");

	let recorded = users
		.can_replace_cross_signing_keys(user_id)
		.await;

	assert!(!recorded, "a refused approval was recorded");

	users.allow_cross_signing_replacement(other)?;
	assert!(users.can_replace_cross_signing_keys(other).await);

	Ok(())
}

async fn protecting(user_id: &UserId) -> Result<Option<Fixture>> {
	let users = [user_id.as_str()];
	let config = Figment::new().merge(("encryption.cross_signing_protected_users", users));

	fixture(config).await
}

/// New cross-signing keys of a user, the last two signed by `root`.
fn identity(user_id: &UserId, root: &Ed25519KeyPair) -> Result<Upload> {
	let signed = |usage| signed_key(user_id, usage, root, &key_pair(usage));

	Ok([
		cross_signing_key(user_id, "master", &public_key(root)),
		signed("self_signing")?,
		signed("user_signing")?,
	])
}

fn signed_key(
	user_id: &UserId,
	usage: &str,
	root: &Ed25519KeyPair,
	pair: &Ed25519KeyPair,
) -> Result<Value> {
	signed_by(root, user_id, cross_signing_key(user_id, usage, &public_key(pair)))
}

fn eves(signature: &str) -> Value { json!({"@eve:localhost": {"ed25519:E": signature}}) }

fn root_only(key: Value) -> Upload { [key, Value::Null, Value::Null] }

fn self_signing_only(key: Value) -> Upload { [Value::Null, key, Value::Null] }

async fn assert_refused(
	services: &Services,
	user_id: &UserId,
	upload: &Upload,
	before: &Rows,
	case: &str,
) {
	let count = services.globals.current_count();
	let error = store(services, user_id, upload)
		.await
		.expect_err(case);

	assert_eq!(error.kind(), Forbidden, "{case}: {error}");
	assert!(error.to_string().contains("protected"), "{case}: {error}");
	assert_eq!(&rows(services, user_id).await, before, "{case}");
	assert_eq!(services.globals.current_count(), count, "{case}: a change was announced");
}

/// Each role's pointer row with the key row it names, byte for byte.
async fn rows(services: &Services, user_id: &UserId) -> Rows {
	let [root, self_signing, user_signing] = pointers(services, user_id).await;
	let row = async |pointer: Option<Vec<u8>>| {
		let pointer = pointer?;
		let key = services.db["keyid_key"]
			.get(&pointer)
			.await
			.ok()?;

		Some((pointer, key.to_vec()))
	};

	[row(root).await, row(self_signing).await, row(user_signing).await]
}

async fn pointers(services: &Services, user_id: &UserId) -> Pointers {
	let pointer = async |map: &str| {
		services.db[map]
			.get(user_id)
			.await
			.ok()
			.map(|pointer| pointer.to_vec())
	};

	let [root, self_signing, user_signing] = POINTERS;

	[pointer(root).await, pointer(self_signing).await, pointer(user_signing).await]
}
