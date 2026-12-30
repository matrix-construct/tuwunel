//! What an upload of cross-signing keys must bring to be stored.

mod protected;
mod removal;

use ruma::{
	UserId,
	api::error::ErrorKind::{InvalidParam, InvalidSignature, MissingParam},
	serde::Raw,
	user_id,
};
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment, utils::BoolExt};
use tuwunel_database::{Deserialized, Json, serialize_key};

use super::{cross_signing_key, key_pair, public_key, signed_by};
use crate::{
	Services,
	test_utils::{fixture, released_after},
};

type Upload = [Value; 3];
type Pointers = [Option<Vec<u8>>; 3];
type Rows = [Option<(Vec<u8>, Vec<u8>)>; 3];

const POINTERS: [&str; 3] =
	["userid_masterkeyid", "userid_selfsigningkeyid", "userid_usersigningkeyid"];

/// A local user's self-signing and user-signing keys must be signed by their
/// master key, uploaded or stored, and every key is named by itself.
///
/// A refused upload stores nothing.
#[tokio::test]
async fn a_local_upload_is_signed_by_the_master_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user_id = user_id!("@signed:localhost");
	let [root, other, own, others] = ["ROOT", "OTHER", "SELF", "USER"].map(key_pair);
	let root_key = |pair| cross_signing_key(user_id, "master", &public_key(pair));
	let own = cross_signing_key(user_id, "self_signing", &public_key(&own));
	let others = cross_signing_key(user_id, "user_signing", &public_key(&others));
	let good_own = signed_by(&root, user_id, own.clone())?;
	let good_others = signed_by(&root, user_id, others.clone())?;
	let good = |own| [root_key(&root), own, good_others.clone()];
	let root_id = format!("ed25519:{}", public_key(&root));
	let other_id = format!("ed25519:{}", public_key(&other));
	let signature = &good_own["signatures"][user_id.as_str()][&root_id];
	let signatures = |signatures| edited(&own, "signatures", signatures);
	let misnamed = json!({"ed25519:NAME": public_key(&other)});
	let misnamed = |key: &Value| edited(key, "keys", misnamed.clone());
	let relabelled = signatures(json!({user_id: {other_id: signature}}));
	let by_mallory = signatures(json!({"@mallory:localhost": {&root_id: signature}}));
	let misnamed_root = [misnamed(&root_key(&root)), Value::Null, Value::Null];
	let refused = [
		("no signature", InvalidSignature, good(own.clone())),
		(
			"another signer",
			InvalidSignature,
			good(signed_by(&other, user_id, own.clone())?),
		),
		("another key ID", InvalidSignature, good(relabelled)),
		("another user", InvalidSignature, good(by_mallory)),
		(
			"no base64",
			InvalidSignature,
			good(signatures(json!({user_id: {&root_id: "!"}}))),
		),
		(
			"other content",
			InvalidSignature,
			good(edited(&good_own, "added", json!("later"))),
		),
		(
			"no canonical form",
			InvalidSignature,
			good(edited(&good_own, "half", json!(0.5))),
		),
		("an unsigned last key", InvalidSignature, [
			root_key(&root),
			good_own.clone(),
			others,
		]),
		("no master key", MissingParam, [Value::Null, good_own.clone(), Value::Null]),
		("no master key", MissingParam, [Value::Null, Value::Null, good_others.clone()]),
		("a misnamed master key", InvalidParam, misnamed_root),
		("a misnamed key", InvalidParam, good(misnamed(&good_own))),
	];

	for (case, kind, upload) in refused {
		let error = store(services, user_id, &upload)
			.await
			.expect_err(case);

		assert_eq!(error.kind(), kind, "{case}: {error}");

		for pointers in POINTERS {
			let stored = &services.db[pointers].get(user_id).await;

			assert!(stored.is_err(), "{case}: {pointers} was written");
		}
	}

	// A master key needs no signature, and signs for a later upload once stored.
	store(services, user_id, &[root_key(&root), Value::Null, Value::Null]).await?;
	store(services, user_id, &[Value::Null, good_own.clone(), good_others.clone()]).await?;

	let error = store(services, user_id, &[root_key(&other), good_own, good_others])
		.await
		.expect_err("signed by the master key the upload replaces");

	assert_eq!(error.kind(), InvalidSignature, "{error}");

	let replaced = [root_key(&other), signed_by(&other, user_id, own)?, Value::Null];

	store(services, user_id, &replaced).await
}

/// An upload replaces a wrong signature stored earlier.
///
/// It is refused if the root key changes while it waits for the lock.
#[tokio::test]
async fn an_upload_is_checked_against_the_root_key_it_joins() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user_id = user_id!("@rotated:localhost");
	let [root, other, own] = ["ROOT", "OTHER", "SELF"].map(key_pair);
	let root_key = |pair| cross_signing_key(user_id, "master", &public_key(pair));
	let good =
		signed_by(&root, user_id, cross_signing_key(user_id, "self_signing", &public_key(&own)))?;

	let eve = "@eve:localhost";
	let mut wrong = good.clone();
	let mut upload = good.clone();
	let mut expected = good;

	wrong["signatures"][user_id.as_str()][format!("ed25519:{}", public_key(&root))] = json!("!");
	wrong["signatures"][eve] = json!({"ed25519:E": "stored"});
	upload["signatures"][eve] = json!({"ed25519:E": "unchecked"});
	expected["signatures"][eve] = json!({"ed25519:E": "stored"});

	let row = (user_id, public_key(&own));
	let upload = [Value::Null, upload, Value::Null];

	store(services, user_id, &[root_key(&root), Value::Null, Value::Null]).await?;
	services.db["keyid_key"].put(&row, Json(&wrong));
	store(services, user_id, &upload).await?;

	let stored: Value = services.db["keyid_key"]
		.qry(&row)
		.await
		.deserialized()?;

	assert_eq!(stored, expected, "the owner's signature, and what others signed before");

	let lock = services.users.replacing_keys.lock(user_id).await;
	let new_root = public_key(&other);
	let replaced_meanwhile = async {
		let row = (user_id, new_root.as_str());

		services.db["keyid_key"].put(row, Json(root_key(&other)));
		services.db["userid_masterkeyid"].insert(user_id, serialize_key(row).expect("row"));
	};

	let error = released_after(lock, replaced_meanwhile, store(services, user_id, &upload))
		.await
		.expect_err("signed by the root key replaced meanwhile");

	assert_eq!(error.kind(), InvalidSignature, "{error}");

	Ok(())
}

/// What another server says of its users is stored as it is.
///
/// Clients check it, as they do any key.
#[tokio::test]
async fn a_remote_users_keys_are_not_checked() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user_id = user_id!("@remote:example.org");
	let [root, own] = ["ROOT", "SELF"].map(|name| public_key(&key_pair(name)));
	let misnamed = edited(
		&cross_signing_key(user_id, "master", &root),
		"keys",
		json!({"ed25519:NAME": root}),
	);

	let unsigned = cross_signing_key(user_id, "self_signing", &own);

	let empty = edited(
		&cross_signing_key(user_id, "master", &root),
		"keys",
		json!({"ed25519:NAME": ""}),
	);

	store(services, user_id, &[empty, Value::Null, Value::Null]).await?;
	store(services, user_id, &[misnamed, unsigned, Value::Null]).await?;

	for pointers in &POINTERS[..2] {
		assert!(services.db[*pointers].get(user_id).await.is_ok(), "{pointers} was not written");
	}

	Ok(())
}

fn edited(key: &Value, field: &str, value: Value) -> Value {
	let mut key = key.clone();

	key[field] = value;
	key
}

async fn store(services: &Services, user_id: &UserId, upload: &Upload) -> Result {
	let [root, own, others] = upload.each_ref().map(|key| {
		key.is_null()
			.is_false()
			.then(|| Raw::from_json_value(key))
	});

	services
		.users
		.add_cross_signing_keys(user_id, &root, &own, &others, true)
		.await
}

/// Each role's pointer row with the key row it names, byte for byte.
///
/// A role is `None` when either row is missing or cannot be read.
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
