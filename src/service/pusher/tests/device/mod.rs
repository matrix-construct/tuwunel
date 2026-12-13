//! A pusher goes with the device that registered it and with no other, and
//! removing every device of a user removes every pusher of theirs.
//!
//! The shared pushkey stands for one browser subscription registered by two
//! accounts, each with `append`. Rows stored before pushers carried their
//! device are written as literal bytes with the pushkey's legacy mapping, so
//! no change to the writer can change the old shape they pin.

use ruma::{DeviceId, UserId, api::client::push::set_pusher::v3::PusherAction, device_id};
use serde_json::{Value as JsonValue, from_slice, from_value, json};
use tuwunel_core::{Result, config::Figment};

use super::{device_for as device, has_pusher};
use crate::{
	Services,
	test_utils::{alice, bob, create_devices, fixture},
};

const PUSHKEY: &str = "shared-pushkey";

const UNMAPPED: &str = "unmapped-pushkey";

const LEGACY_ROW: &[u8] = br#"{"pushkey":"shared-pushkey","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en"}"#;

const LEGACY_APPEND_ROW: &[u8] = br#"{"pushkey":"shared-pushkey","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en","append":true}"#;

const UNMAPPED_ROW: &[u8] = br#"{"pushkey":"unmapped-pushkey","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en"}"#;

const RECORDED_ROW: &[u8] = br#"{"pushkey":"shared-pushkey","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en","device_id":"RECORDED"}"#;

const UNREADABLE_ROW: &[u8] = br#"{"pushkey":"shared-pushkey","app_id":"org.example.app","kind":"http","data":{"url":"https://push.example.org/_matrix/push/v1/notify"},"app_display_name":"Tuwunel Test","device_display_name":"Phone","lang":"en","device_id":5}"#;

/// A registration records its device in the pusher's own row.
///
/// The row preserves the posted action and still reads as a plain pusher. The
/// registration writes no legacy mapping, and each sharer reads back their own
/// device.
#[tokio::test]
async fn a_registration_records_its_device_in_the_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	share(services).await?;

	let row = services.db["senderkey_pusher"]
		.qry(&(alice(), PUSHKEY))
		.await?;

	let row: JsonValue = from_slice(&row)?;
	let legacy = services.db["pushkey_deviceid"].get(PUSHKEY).await;

	assert_eq!(row["device_id"], device(alice()).as_str(), "the row names alice's device");
	assert_eq!(row["append"], true, "the posted action is kept whole");
	assert!(has_pusher(services, alice(), PUSHKEY).await, "the row reads as a pusher");
	assert_eq!(services.pusher.get_pushers(bob()).await.len(), 1, "bob's reads too");
	assert!(legacy.is_err(), "no legacy mapping is written");

	for user in [alice(), bob()] {
		let registrant = services
			.pusher
			.get_pusher_device(user, PUSHKEY)
			.await?;

		assert_eq!(registrant, device(user), "each sharer's own device");
	}

	Ok(())
}

/// A row's own device decides, whatever the pushkey's legacy mapping names.
///
/// Only the recorded device's removal takes the pusher; the device the
/// mapping names leaves it.
#[tokio::test]
async fn a_rows_device_outranks_the_legacy_mapping() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let recorded = device_id!("RECORDED");
	let mapped = device(alice());

	create_devices(&services.users, alice(), &[mapped, recorded]).await?;
	seed_legacy(services, alice(), RECORDED_ROW);

	let registrant = services
		.pusher
		.get_pusher_device(alice(), PUSHKEY)
		.await?;

	assert_eq!(registrant, recorded, "the row's device is read first");

	services
		.users
		.remove_device(alice(), mapped)
		.await;

	assert!(has_pusher(services, alice(), PUSHKEY).await, "the mapped device has none");

	services
		.users
		.remove_device(alice(), recorded)
		.await;

	assert!(!has_pusher(services, alice(), PUSHKEY).await, "the recorded device's went");

	Ok(())
}

/// An unreadable device in a pusher row makes the lookup fail.
///
/// The legacy mapping is shared by every user of the pushkey, so it may name
/// another user's device; only a missing row or a row recording none falls
/// back to it.
#[tokio::test]
async fn an_unreadable_rows_device_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user = alice();

	create_devices(&services.users, user, &[device(user)]).await?;
	seed_legacy(services, user, UNREADABLE_ROW);

	let registrant = services
		.pusher
		.get_pusher_device(user, PUSHKEY)
		.await;

	assert!(registrant.is_err(), "the legacy mapping is not read for it");

	Ok(())
}

/// A re-registration from another device of the same user moves the pusher to
/// that device.
///
/// Removing the earlier device keeps the pusher, and removing the later one
/// deletes it.
#[tokio::test]
async fn a_re_registration_moves_the_pusher_to_its_device() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user = alice();
	let append = false;
	let earlier = device_id!("EARLIER");
	let later = device_id!("LATER");

	create_devices(&services.users, user, &[earlier, later]).await?;
	register_as(services, user, earlier, PUSHKEY, append).await?;
	register_as(services, user, later, PUSHKEY, append).await?;

	let registrant = services
		.pusher
		.get_pusher_device(user, PUSHKEY)
		.await?;

	assert_eq!(registrant, later, "the later device owns it");

	services.users.remove_device(user, earlier).await;

	assert!(
		has_pusher(services, user, PUSHKEY).await,
		"the earlier device's removal keeps it"
	);

	services.users.remove_device(user, later).await;

	assert!(!has_pusher(services, user, PUSHKEY).await, "the later device's took it");

	Ok(())
}

/// Removing the first sharer's device removes only their pusher.
///
/// The later registration must not have taken over the earlier one's device.
#[tokio::test]
async fn the_first_sharers_device_takes_only_their_pusher() -> Result {
	removal_in_order(alice(), bob()).await
}

/// Removing the last sharer's device removes only their pusher.
///
/// The removal must leave the other sharer's device mapping in place.
#[tokio::test]
async fn the_last_sharers_device_takes_only_their_pusher() -> Result {
	removal_in_order(bob(), alice()).await
}

/// One sharer deleting their pusher leaves the other's removable by device.
///
/// An explicit delete must not erase the device the other sharer registered
/// from.
#[tokio::test]
async fn a_sharers_delete_leaves_the_others_device_mapping() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	share(services).await?;
	services
		.pusher
		.set_pusher(alice(), device(alice()), &delete_action()?)
		.await?;

	assert!(!has_pusher(services, alice(), PUSHKEY).await, "alice deleted alice's");
	assert!(has_pusher(services, bob(), PUSHKEY).await, "bob's is untouched");

	services
		.users
		.remove_device(bob(), device(bob()))
		.await;

	assert!(!has_pusher(services, bob(), PUSHKEY).await, "bob's went with bob's device");

	Ok(())
}

/// A pusher stored before rows carried a device is found by its mapping.
///
/// Both stored shapes, with and without `append`, are found, and each reads
/// back the device the legacy mapping names.
#[tokio::test]
async fn a_legacy_pusher_goes_with_its_mapped_device() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	legacy_sharers(services).await?;

	let registrant = services
		.pusher
		.get_pusher_device(alice(), PUSHKEY)
		.await?;

	assert_eq!(registrant, device(alice()), "the legacy mapping is read");

	services
		.users
		.remove_device(alice(), device(alice()))
		.await;

	assert!(!has_pusher(services, alice(), PUSHKEY).await, "the plain row is found");

	seed_legacy(services, bob(), LEGACY_APPEND_ROW);
	services
		.users
		.remove_device(bob(), device(bob()))
		.await;

	assert!(!has_pusher(services, bob(), PUSHKEY).await, "the appended row is found");

	Ok(())
}

/// Another user registering a legacy pusher's pushkey leaves its mapping.
///
/// The legacy pusher's own device therefore still removes it, and the new
/// registration's pusher stays.
#[tokio::test]
async fn a_legacy_pusher_survives_another_users_registration() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	legacy_sharers(services).await?;
	register(services, bob(), PUSHKEY, true).await?;
	services
		.users
		.remove_device(alice(), device(alice()))
		.await;

	assert!(!has_pusher(services, alice(), PUSHKEY).await, "alice's legacy pusher went");
	assert!(has_pusher(services, bob(), PUSHKEY).await, "bob's stays");

	Ok(())
}

/// Another user deleting their pusher of a legacy pusher's pushkey leaves the
/// legacy mapping in place.
///
/// The legacy column is a fallback nothing deletes any more, so the legacy
/// pusher's device still removes it afterwards.
#[tokio::test]
async fn a_legacy_mapping_survives_another_users_delete() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	legacy_sharers(services).await?;
	register(services, bob(), PUSHKEY, true).await?;
	services
		.pusher
		.set_pusher(bob(), device(bob()), &delete_action()?)
		.await?;

	let mapped = services.db["pushkey_deviceid"]
		.get(PUSHKEY)
		.await?;

	assert_eq!(&*mapped, device(alice()).as_bytes(), "the legacy row still names alice's");

	services
		.users
		.remove_device(alice(), device(alice()))
		.await;

	assert!(!has_pusher(services, alice(), PUSHKEY).await, "alice's legacy pusher went");

	Ok(())
}

/// Removing every device of a user removes every pusher of theirs.
///
/// That includes a pusher no device mapping names, which no device removal
/// finds.
#[tokio::test]
async fn removing_every_device_removes_every_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_devices(&services.users, alice(), &[device(alice())]).await?;
	register(services, alice(), PUSHKEY, false).await?;
	services.db["senderkey_pusher"].put_raw((alice(), UNMAPPED), UNMAPPED_ROW);
	services.users.remove_devices(alice(), None).await;

	assert!(has_no_pushers(services, alice()).await, "no pusher is left");

	Ok(())
}

/// Deactivating a user removes every pusher of theirs.
///
/// The user has no device left to remove, so only the sweep reaches the
/// pusher.
#[tokio::test]
async fn deactivation_removes_every_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	create_devices(&services.users, alice(), &[]).await?;
	services.db["senderkey_pusher"].put_raw((alice(), UNMAPPED), UNMAPPED_ROW);
	services.users.deactivate_account(alice()).await?;

	assert!(has_no_pushers(services, alice()).await, "no pusher is left");

	Ok(())
}

/// Removing every device but one keeps that device's pusher.
///
/// A password change that logs out the other sessions does this. A pusher no
/// device mapping names survives too, since no sweep runs.
#[tokio::test]
async fn keeping_a_device_keeps_its_pusher() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let kept = device_id!("KEPT");
	let other = device_id!("OTHER");

	create_devices(&services.users, alice(), &[kept, other]).await?;
	register_as(services, alice(), kept, "kept-pushkey", false).await?;
	register_as(services, alice(), other, "other-pushkey", false).await?;
	services.db["senderkey_pusher"].put_raw((alice(), UNMAPPED), UNMAPPED_ROW);
	services
		.users
		.remove_devices(alice(), Some(kept))
		.await;

	assert!(has_pusher(services, alice(), "kept-pushkey").await, "the kept device's stays");
	assert!(!has_pusher(services, alice(), "other-pushkey").await, "the other's went");
	assert!(has_pusher(services, alice(), UNMAPPED).await, "nothing swept it");

	Ok(())
}

/// Both users register the shared pushkey, then each one's device is removed,
/// `first` before `second`.
///
/// Alice always registers before Bob, so the order of removal alone varies.
async fn removal_in_order(first: &UserId, second: &UserId) -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	share(services).await?;
	services
		.users
		.remove_device(first, device(first))
		.await;

	let device_kept = services
		.users
		.device_exists(second, device(second))
		.await;

	assert!(!has_pusher(services, first, PUSHKEY).await, "the first went with its device");
	assert!(has_pusher(services, second, PUSHKEY).await, "the second stays");
	assert!(device_kept, "the second's device stays");

	services
		.users
		.remove_device(second, device(second))
		.await;

	assert!(!has_pusher(services, second, PUSHKEY).await, "the second went with its device");

	Ok(())
}

/// Alice, then Bob, register the shared pushkey from their own devices.
///
/// Both send `append`, so neither registration deletes the other's pusher.
async fn share(services: &Services) -> Result {
	create_devices(&services.users, alice(), &[device(alice())]).await?;
	create_devices(&services.users, bob(), &[device(bob())]).await?;
	register(services, alice(), PUSHKEY, true).await?;
	register(services, bob(), PUSHKEY, true).await
}

/// Creates both users' devices and stores Alice's pusher in the legacy shape.
///
/// The legacy mapping names Alice's device.
async fn legacy_sharers(services: &Services) -> Result {
	create_devices(&services.users, alice(), &[device(alice())]).await?;
	create_devices(&services.users, bob(), &[device(bob())]).await?;
	seed_legacy(services, alice(), LEGACY_ROW);

	Ok(())
}

async fn register(services: &Services, user: &UserId, pushkey: &str, append: bool) -> Result {
	register_as(services, user, device(user), pushkey, append).await
}

async fn register_as(
	services: &Services,
	user: &UserId,
	device: &DeviceId,
	pushkey: &str,
	append: bool,
) -> Result {
	let action = from_value(json!({
		"kind": "http",
		"app_id": "org.example.app",
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": device.as_str(),
		"lang": "en",
		"data": { "url": "https://push.example.org/_matrix/push/v1/notify" },
		"append": append,
	}))?;

	services
		.pusher
		.set_pusher(user, device, &action)
		.await?;

	Ok(())
}

fn delete_action() -> Result<PusherAction> {
	let action = from_value(json!({
		"app_id": "org.example.app",
		"pushkey": PUSHKEY,
		"kind": null,
	}))?;

	Ok(action)
}

/// Writes `row` as the user's pusher of the shared pushkey, with the pushkey's
/// legacy mapping to their device.
///
/// Earlier releases stored the device in that mapping, apart from the pusher.
fn seed_legacy(services: &Services, user: &UserId, row: &[u8]) {
	services.db["senderkey_pusher"].put_raw((user, PUSHKEY), row);
	services.db["pushkey_deviceid"].insert(PUSHKEY, device(user));
}

async fn has_no_pushers(services: &Services, user: &UserId) -> bool {
	services.pusher.get_pushers(user).await.is_empty()
}
