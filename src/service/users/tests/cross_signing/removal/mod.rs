//! What removing a device leaves of the user's cross-signing keys.
//!
//! Both kinds of key share the column `keyid_key`, so a "device" named as a
//! cross-signing key names that key's row. Clients and administrators choose
//! the ID a removal is given, and no such device needs to exist.

use ruma::{DeviceId, UserId, device_id, user_id};
use serde_json::{from_value, json};
use tuwunel_core::{Result, config::Figment};

use super::{POINTERS, Rows, rows};
use crate::{
	Services,
	test_utils::{create_devices, damage, fixture},
	users::tests::{key_pair, public_key, signed_upload},
};

/// Removing a device named as a cross-signing key leaves that key stored.
///
/// A real device's keys still go with the device.
#[tokio::test]
async fn a_removed_device_takes_no_cross_signing_key() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let users = &services.users;
	let user_id = user_id!("@removing:localhost");
	let device_id = device_id!("REAL");
	let row = (user_id, device_id);
	let device_keys =
		from_value(json!({"user_id": user_id, "device_id": device_id, "keys": {}}))?;

	let (key_ids, before) = stored_identity(services, user_id).await?;

	create_devices(users, user_id, &[device_id]).await?;
	users
		.add_device_keys(user_id, device_id, &device_keys)
		.await?;

	for key_id in &key_ids {
		users
			.remove_device(user_id, <&DeviceId>::from(key_id.as_str()))
			.await;

		assert_eq!(rows(services, user_id).await, before, "{key_id} was removed");
	}

	assert!(services.db["keyid_key"].contains(&row).await, "the device has no keys");

	users.remove_device(user_id, device_id).await;

	assert!(!services.db["keyid_key"].contains(&row).await, "the device's keys stayed");
	assert_eq!(rows(services, user_id).await, before);

	Ok(())
}

/// A removal that cannot tell whose row it is leaves the row.
///
/// Each pointer column is made unreadable in turn, and any of them could name
/// the key.
#[tokio::test]
async fn an_unreadable_pointer_keeps_the_key() -> Result {
	let config = Figment::new().merge(("rocksdb.cache_capacity_mb", 0.0));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user_id = user_id!("@unreadable:localhost");
	let (key_ids, before) = stored_identity(services, user_id).await?;

	for (key_id, pointers) in key_ids.iter().zip(POINTERS) {
		let damage = damage(services, pointers).await?;

		services
			.users
			.remove_device(user_id, <&DeviceId>::from(key_id.as_str()))
			.await;

		damage.repair()?;

		assert_eq!(rows(services, user_id).await, before, "{pointers}: the key was removed");
	}

	Ok(())
}

/// Stores new cross-signing keys, and returns their public keys and rows.
///
/// All three are checked to be there, so that only a removal can lose one.
async fn stored_identity(services: &Services, user_id: &UserId) -> Result<([String; 3], Rows)> {
	let pairs = ["ROOT", "SELF", "USER"].map(key_pair);
	let [root, self_signing, user_signing] = signed_upload(user_id, &pairs)?;

	services
		.users
		.add_cross_signing_keys(user_id, &root, &self_signing, &user_signing, false)
		.await?;

	let rows = rows(services, user_id).await;

	assert!(rows.iter().all(Option::is_some), "the keys were not stored");

	Ok((pairs.each_ref().map(public_key), rows))
}
