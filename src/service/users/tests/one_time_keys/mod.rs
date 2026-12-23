//! These tests follow a device's one-time and fallback keys from upload
//! through claim.
//!
//! Uploads and claims of one device's keys run one at a time, so neither acts
//! on keys another is changing, and a claim marks the keys as changed only when
//! it changes them.

use std::{collections::BTreeMap, iter::once, pin::pin, slice::from_ref, sync::Arc};

use futures::{StreamExt, TryStreamExt, future::join3};
use ruma::{
	DeviceId, OneTimeKeyAlgorithm, OneTimeKeyId, OwnedOneTimeKeyId, UInt, UserId, device_id,
	encryption::OneTimeKey, serde::Raw, user_id,
};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Deserialized, Json, Map};

use crate::{
	test_utils::{assert_pending, create_devices, fixture, released_after},
	users::Service,
};

type OneTimeKeys = BTreeMap<OwnedOneTimeKeyId, Raw<OneTimeKey>>;
type Row = (Vec<u8>, Vec<u8>);

#[tokio::test]
async fn unused_fallback_keys_stay_with_their_device() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@fallback:localhost");
	let device_id = device_id!("FALLBACK");
	let longer_id = device_id!("FALLBACK2");

	create_devices(users, user_id, &[device_id, longer_id]).await?;

	let key_id = <&OneTimeKeyId>::try_from("signed_curve25519:AAAAAQ")?;
	let key: Raw<OneTimeKey> = from_value(json!("fallback key"))?;

	users
		.add_fallback_keys(user_id, longer_id, once((key_id, &key)))
		.await?;

	assert_eq!(unused_algorithms(users, user_id, device_id).await, []);
	assert_eq!(unused_algorithms(users, user_id, longer_id).await, [
		OneTimeKeyAlgorithm::SignedCurve25519
	]);

	users
		.claim_one_time_key(user_id, longer_id, &OneTimeKeyAlgorithm::SignedCurve25519)
		.await?;

	assert_eq!(unused_algorithms(users, user_id, longer_id).await, []);

	Ok(())
}

async fn unused_algorithms(
	users: &Service,
	user_id: &UserId,
	device_id: &DeviceId,
) -> Vec<OneTimeKeyAlgorithm> {
	users
		.unused_fallback_key_algorithms(user_id, device_id)
		.collect()
		.await
}

/// A cleared pool issues none of the keys a restore put back.
///
/// A pool restored from an older backup reissues an already claimed key. Once
/// cleared, every device's count reads zero, the fallback key still answers,
/// and a fresh upload is taken.
#[tokio::test]
async fn cleared_pool_issues_no_restored_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let bob = user_id!("@bob:localhost");
	let (phone, laptop, tablet) =
		(device_id!("PHONE"), device_id!("LAPTOP"), device_id!("TABLET"));

	let devices = [(alice, phone), (alice, laptop), (bob, tablet)];
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone, laptop]).await?;
	create_devices(users, bob, &[tablet]).await?;

	for (user_id, device_id) in devices {
		upload_one_time_keys(users, user_id, device_id, &["AAAAAA", "AAAAAQ"]).await?;
	}

	let fallback_id = <&OneTimeKeyId>::try_from("curve25519:fallback")?;
	let fallback: Raw<OneTimeKey> = from_value(json!("fallback key"))?;

	users
		.add_fallback_keys(alice, phone, once((fallback_id, &fallback)))
		.await?;

	let otk = pool(users);
	let backup = rows(otk).await?;
	let (claimed, _) = users
		.claim_one_time_key(alice, phone, &curve25519)
		.await?;

	restore(otk, &backup);
	let (again, _) = users
		.claim_one_time_key(alice, phone, &curve25519)
		.await?;

	assert_eq!(again, claimed, "a restored pool issues a claimed key again");

	restore(otk, &backup);
	let marked = users.last_one_time_keys_update(alice).await;

	assert_eq!(users.clear_one_time_keys(None).await?, (6, 3));
	assert!(users.last_one_time_keys_update(alice).await > marked);

	for (user_id, device_id) in devices {
		let counts = users
			.count_one_time_keys(user_id, device_id)
			.await;

		assert!(counts.values().all(|&count| count == UInt::MIN), "{device_id}: {counts:?}");
	}

	let (served, _) = users
		.claim_one_time_key(alice, phone, &curve25519)
		.await?;

	assert_eq!(served, fallback_id, "a cleared pool issues only the fallback key");

	upload_one_time_keys(users, alice, phone, &["AAAAAg"]).await?;

	let (fresh, _) = users
		.claim_one_time_key(alice, phone, &curve25519)
		.await?;

	assert_eq!(fresh.as_str(), "curve25519:AAAAAg");

	Ok(())
}

/// Clearing one user's keys leaves everyone else's.
///
/// The rows of that user's deleted device are removed with the rest.
#[tokio::test]
async fn clearing_one_users_keys_leaves_the_others() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let bob = user_id!("@bob:localhost");
	let (phone, tablet, watch) = (device_id!("PHONE"), device_id!("TABLET"), device_id!("WATCH"));
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone]).await?;
	create_devices(users, bob, &[tablet, watch]).await?;

	for (user_id, device_id) in [(alice, phone), (bob, tablet), (bob, watch)] {
		upload_one_time_keys(users, user_id, device_id, &["AAAAAA", "AAAAAQ"]).await?;
	}

	let otk = pool(users);
	let backup = rows(otk).await?;

	users.remove_device(bob, watch).await;
	restore(otk, &backup);

	assert_eq!(users.clear_one_time_keys(Some(bob)).await?, (4, 2));
	assert_eq!(rows(otk).await?.len(), 2);

	let counts = users.count_one_time_keys(alice, phone).await;

	assert_eq!(counts.get(&curve25519), Some(&UInt::from(2_u32)));

	Ok(())
}

/// A row that does not read as a key is cleared and counted too.
///
/// Counting it means a clearing never reports an empty pool while a row
/// remains.
#[tokio::test]
async fn a_row_that_does_not_read_as_a_key_is_cleared_too() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");

	create_devices(users, alice, &[phone]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAA"]).await?;

	let otk = pool(users);

	otk.insert(b"not a key row", b"one-time key");

	assert_eq!(users.clear_one_time_keys(None).await?, (2, 1));
	assert_eq!(rows(otk).await?, []);

	Ok(())
}

/// An upload waiting on another's commit skips the key that commit stored.
///
/// An upload checking its keys before the lock would miss the row written
/// meanwhile and store the key a second time, so the device would count three.
#[tokio::test]
async fn concurrent_uploads_store_one_row_per_key_id() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone]).await?;

	// Warms the pool's prefix, so the upload's scan cannot pause at a seek.
	upload_one_time_keys(users, alice, phone, &["AAAAAQ"]).await?;

	let otk = pool(users);
	let keys = one_time_keys(&["AAAAAA"])?;
	let lock = users.lock_one_time_keys(alice, phone).await;
	let uploaded_meanwhile =
		async { otk.put((alice, phone, u64::MAX, "curve25519:AAAAAA"), Json("one-time key")) };

	let upload = users.add_one_time_keys(alice, phone, &keys, 256);

	released_after(lock, uploaded_meanwhile, upload).await?;

	let counts = users.count_one_time_keys(alice, phone).await;

	assert_eq!(counts.get(&curve25519), Some(&UInt::from(2_u32)));

	Ok(())
}

#[tokio::test]
async fn reupload_counts_duplicates_against_the_limit() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAA"]).await?;

	let keys = one_time_keys(&["AAAAAA", "AAAAAQ", "AAAAAg"])?;

	users
		.add_one_time_keys(alice, phone, &keys, 2)
		.await?;

	let claim = || users.claim_one_time_key(alice, phone, &curve25519);

	assert_eq!(claim().await?.0.as_str(), "curve25519:AAAAAA");
	assert_eq!(claim().await?.0.as_str(), "curve25519:AAAAAQ");

	claim()
		.await
		.expect_err("the pool holds no third key");

	Ok(())
}

/// A held key past an upload's limit does not count toward the held keys
/// within it.
///
/// The scan stops once it has found every key within the limit, so a key
/// counted from past it would stop the scan early and leave a held key to be
/// stored a second time.
#[tokio::test]
async fn a_held_key_past_the_limit_does_not_end_the_scan() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAQ"]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAA"]).await?;

	let keys = one_time_keys(&["AAAAAA", "AAAAAQ"])?;

	users
		.add_one_time_keys(alice, phone, &keys, 1)
		.await?;

	let counts = users.count_one_time_keys(alice, phone).await;

	assert_eq!(counts.get(&curve25519), Some(&UInt::from(2_u32)));

	Ok(())
}

/// An upload whose read of the pool fails stores none of its keys.
///
/// An upload reading the failure as an empty pool would store a held key a
/// second time, and two claims could each be issued it.
#[tokio::test]
async fn failed_pool_read_fails_the_upload() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");

	create_devices(users, alice, &[phone]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAA"]).await?;
	put_unreadable_row(users, alice, phone);

	upload_one_time_keys(users, alice, phone, &["AAAAAA", "AAAAAQ"])
		.await
		.expect_err("the pool read fails");

	assert_eq!(rows(pool(users)).await?.len(), 2);

	Ok(())
}

/// Puts a row in the device's pool that sorts ahead of its keys and does not
/// read as one.
///
/// Its count is one byte where a `u64` takes eight, so a scan of the pool
/// yields an error before any key the device holds.
fn put_unreadable_row(users: &Service, user_id: &UserId, device_id: &DeviceId) {
	let key = [user_id.as_bytes(), device_id.as_bytes(), &[0]].join(&0xFF);

	pool(users).insert(&key, b"one-time key");
}

/// A fallback claim waiting on an upload serves and marks the key it stored.
///
/// A claim reading the key before the lock would serve the replaced key and
/// write it back, marked used, over the upload.
#[tokio::test]
async fn fallback_claim_takes_the_key_uploaded_meanwhile() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");
	let (first, second) = ("curve25519:AAAAAA", "curve25519:AAAAAQ");
	let row = (alice, phone, &curve25519);
	let fallback = &users.db.userdeviceidalgorithm_fallback;

	create_devices(users, alice, &[phone]).await?;
	upload_fallback_key(users, alice, phone, first).await?;

	let lock = users.lock_one_time_keys(alice, phone).await;
	let uploaded_meanwhile = async { fallback.put(row, fallback_entry(second, false)) };
	let claim = users.claim_one_time_key(alice, phone, &curve25519);
	let (served, _) = released_after(lock, uploaded_meanwhile, claim).await?;

	assert_eq!(served.as_str(), second);
	assert_eq!(stored_fallback(fallback, row).await?, fallback_entry(second, true).0);

	Ok(())
}

async fn upload_fallback_key(
	users: &Service,
	user_id: &UserId,
	device_id: &DeviceId,
	key_id: &str,
) -> Result {
	let key_id = <&OneTimeKeyId>::try_from(key_id)?;
	let key: Raw<OneTimeKey> = from_value(json!("fallback key"))?;

	users
		.add_fallback_keys(user_id, device_id, once((key_id, &key)))
		.await
}

fn fallback_entry(key_id: &str, used: bool) -> Json<Value> {
	Json(json!({"key_id": key_id, "key": "fallback key", "used": used}))
}

async fn stored_fallback(
	fallback: &Arc<Map>,
	row: (&UserId, &DeviceId, &OneTimeKeyAlgorithm),
) -> Result<Value> {
	let Json(stored) = fallback.qry(&row).await.deserialized()?;

	Ok(stored)
}

/// A fallback upload waiting on a claim replaces the key the claim marked used.
///
/// An upload that did not wait could be overwritten by the claim's rewrite of
/// the key it read, leaving the device a used key it had replaced.
#[tokio::test]
async fn fallback_upload_waits_for_a_claim() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");
	let (first, second) = ("curve25519:AAAAAA", "curve25519:AAAAAQ");
	let row = (alice, phone, &curve25519);
	let fallback = &users.db.userdeviceidalgorithm_fallback;

	create_devices(users, alice, &[phone]).await?;
	upload_fallback_key(users, alice, phone, first).await?;

	let lock = users.lock_one_time_keys(alice, phone).await;
	let claimed_meanwhile = async { fallback.put(row, fallback_entry(first, true)) };
	let upload = upload_fallback_key(users, alice, phone, second);

	released_after(lock, claimed_meanwhile, upload).await?;

	assert_eq!(stored_fallback(fallback, row).await?, fallback_entry(second, false).0);

	Ok(())
}

/// A claim finding the pool empty serves no fallback key uploaded after that.
///
/// The claim holds the device's key lock from its pool read through its
/// fallback read. Were it to let go between them, a one-time key upload and a
/// fallback key upload queued behind it could both land in the gap, and the
/// claim would serve the new fallback key while the one-time key stayed unused.
#[tokio::test]
async fn missed_claim_serves_no_fallback_uploaded_meanwhile() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone]).await?;

	// Each waits on the lock, queued in this order.
	let lock = users.lock_one_time_keys(alice, phone).await;
	let claim = pin!(users.claim_one_time_key(alice, phone, &curve25519));
	let claim = assert_pending(claim);
	let upload = pin!(upload_one_time_keys(users, alice, phone, &["AAAAAA"]));
	let upload = assert_pending(upload);
	let fallback = pin!(upload_fallback_key(users, alice, phone, "curve25519:AAAAAQ"));
	let fallback = assert_pending(fallback);

	drop(lock);

	let (claimed, uploaded, fallback_uploaded) = join3(claim, upload, fallback).await;

	uploaded?;
	fallback_uploaded?;

	let error = claimed.expect_err("the pool and the fallback key were both empty");

	assert!(error.is_missing(), "{error}");

	let counts = users.count_one_time_keys(alice, phone).await;
	let unused = unused_algorithms(users, alice, phone).await;

	assert_eq!(counts.get(&curve25519), Some(&UInt::from(1_u32)));
	assert_eq!(
		unused,
		from_ref(&curve25519),
		"the fallback key uploaded meanwhile stays unused"
	);

	Ok(())
}

/// A claim whose read of the pool fails serves no fallback key.
///
/// A claim reading the failure as an empty pool would serve the fallback key,
/// and mark it used, while the device still held a one-time key.
#[tokio::test]
async fn failed_pool_read_serves_no_fallback_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");

	create_devices(users, alice, &[phone]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAA"]).await?;
	upload_fallback_key(users, alice, phone, "curve25519:AAAAAQ").await?;
	put_unreadable_row(users, alice, phone);

	users
		.claim_one_time_key(alice, phone, &curve25519)
		.await
		.expect_err("the pool read fails");

	let unused = unused_algorithms(users, alice, phone).await;

	assert_eq!(unused, [curve25519], "the fallback key stays unused");
	assert_eq!(rows(pool(users)).await?.len(), 2);

	Ok(())
}

/// A one-time key claim marks the device's keys as changed only when it removes
/// a key.
///
/// The mark wakes the device's syncs, and a claim on an empty pool changes
/// nothing they would report.
#[tokio::test]
async fn claim_marks_only_a_removal() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");
	let claim = || users.claim_one_time_key(alice, phone, &curve25519);

	create_devices(users, alice, &[phone]).await?;
	upload_one_time_keys(users, alice, phone, &["AAAAAA"]).await?;

	let uploaded = users.last_one_time_keys_update(alice).await;

	claim().await?;

	let claimed = users.last_one_time_keys_update(alice).await;

	assert!(claimed > uploaded, "the removal is marked");
	assert_eq!(rows(pool(users)).await?, []);

	claim().await.expect_err("the pool is empty");

	assert_eq!(users.last_one_time_keys_update(alice).await, claimed);

	Ok(())
}

/// Only the claim that first serves a fallback key marks the device's keys as
/// changed.
///
/// A used key is served again without a write, so a second claim leaves the
/// mark, and the device's syncs, alone. Uploading the same key again keeps it
/// used, and new JSON under the same ID replaces it.
#[tokio::test]
async fn fallback_flip_marks_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let alice = user_id!("@alice:localhost");
	let phone = device_id!("PHONE");
	let curve25519 = OneTimeKeyAlgorithm::from("curve25519");
	let claim = || users.claim_one_time_key(alice, phone, &curve25519);

	create_devices(users, alice, &[phone]).await?;
	upload_fallback_key(users, alice, phone, "curve25519:AAAAAA").await?;

	let uploaded = users.last_one_time_keys_update(alice).await;
	let (served, _) = claim().await?;
	let flipped = users.last_one_time_keys_update(alice).await;
	let unused = unused_algorithms(users, alice, phone).await;

	assert!(flipped > uploaded, "the first claim is marked");
	assert_eq!(unused, []);

	let (again, _) = claim().await?;

	assert_eq!(again, served, "a used fallback key is served again");
	assert_eq!(users.last_one_time_keys_update(alice).await, flipped);

	upload_fallback_key(users, alice, phone, "curve25519:AAAAAA").await?;

	let unused = unused_algorithms(users, alice, phone).await;

	assert_eq!(unused, [], "an identical upload keeps the key used");
	assert_eq!(users.last_one_time_keys_update(alice).await, flipped);

	let key_id = <&OneTimeKeyId>::try_from("curve25519:AAAAAA")?;
	let rotated: Raw<OneTimeKey> = from_value(json!("rotated key"))?;

	users
		.add_fallback_keys(alice, phone, once((key_id, &rotated)))
		.await?;

	let unused = unused_algorithms(users, alice, phone).await;

	assert_eq!(unused, [curve25519], "new JSON under the same ID replaces the key");

	Ok(())
}

async fn upload_one_time_keys(
	users: &Service,
	user_id: &UserId,
	device_id: &DeviceId,
	names: &[&str],
) -> Result {
	users
		.add_one_time_keys(user_id, device_id, &one_time_keys(names)?, 256)
		.await
}

fn one_time_keys(names: &[&str]) -> Result<OneTimeKeys> {
	names
		.iter()
		.map(|name| -> Result<_> {
			let id = OwnedOneTimeKeyId::try_from(format!("curve25519:{name}"))?;

			Ok((id, from_value(json!("one-time key"))?))
		})
		.collect()
}

/// The one-time-key pool, which a backup copies and a restore puts back.
fn pool(users: &Service) -> &Arc<Map> {
	users
		.db
		.onetimekeyid4225_otk
		.as_ref()
		.expect("the one-time-key column should be open")
}

async fn rows(map: &Arc<Map>) -> Result<Vec<Row>> {
	map.raw_stream()
		.map_ok(|(key, val)| (key.to_vec(), val.to_vec()))
		.try_collect()
		.await
}

/// Puts rows back as a restore from a backup does.
fn restore(map: &Map, rows: &[Row]) {
	for (key, val) in rows {
		map.insert(key, val);
	}
}
