//! These tests follow the global count across a restore from an older backup.
//!
//! A restore takes the count back to the backup's, while a device keeps the
//! sync token it was issued since; the count is advanced past that token so
//! new events are numbered where the device looks for them.

use futures::StreamExt;
use ruma::{device_id, user_id};
use serde_json::json;
use tuwunel_core::{Result, config::Figment};

use crate::{
	Services,
	test_utils::{create_devices, fixture, phased_fixture},
};

/// The `global` key holding the dispatched count, which a backup copies.
const COUNTER: &[u8] = b"c";

/// The device's position past the restored count, as a client keeps it.
const SINCE: &[u8] = b"test since";

/// After a restore, only an advanced count delivers to a device whose token is
/// past the backup's count.
///
/// Phase 0 queues a message, takes the device's token past it, and puts the
/// count back to what it was before: the state a restore leaves. Phase 1 opens
/// that database, as the server started on a restored copy does. A message
/// numbered beneath the token is never returned, and once the count is
/// advanced the next message is.
#[tokio::test]
async fn advanced_count_delivers_past_a_restored_token() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let global = &services.db["global"];
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let phone = device_id!("PHONE");

	if phase == 0 {
		create_devices(&services.users, alice, &[]).await?;
		create_devices(&services.users, bob, &[phone]).await?;

		let backup = global.get_blocking(COUNTER)?.to_vec();

		for n in 0..5 {
			send(services, n);
		}

		let since = services.globals.wait_pending().await?;

		global.insert(SINCE, since.to_be_bytes());
		global.insert(COUNTER, backup);

		return services.db.engine.sync();
	}

	let since = u64::from_be_bytes(global.get_blocking(SINCE)?.as_ref().try_into()?);

	assert!(services.globals.current_count() < since, "the restored count is behind");

	let missed = send(services, 5);

	assert!(missed <= since, "a message after the restore is numbered beneath the token");
	assert_eq!(delivered(services, since).await, 0, "and the device never receives it");

	let prev = services.globals.advance_count(since)?;

	assert_eq!(prev, missed, "the count before is reported");
	assert_eq!(services.globals.current_count(), since);

	let reached = send(services, 6);

	assert!(reached > since, "a message after the advance is numbered past the token");
	assert_eq!(delivered(services, since).await, 1, "and the device receives it");

	Ok(())
}

/// The count advances to the floor it is given and never back.
///
/// The new count is stored, so a restart resumes from it.
#[tokio::test]
async fn count_advances_and_is_kept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let globals = &fixture.services.globals;
	let global = &fixture.services.db["global"];
	let start = globals.current_count();
	let floor = start.saturating_add(1_000);

	assert_eq!(globals.advance_count(floor)?, start);
	assert_eq!(globals.current_count(), floor);
	assert_eq!(global.get_blocking(COUNTER)?.as_ref(), floor.to_be_bytes());

	assert_eq!(globals.advance_count(start)?, floor, "a lower floor is left alone");
	assert_eq!(globals.current_count(), floor);
	assert_eq!(*globals.next_count(), floor.saturating_add(1));

	Ok(())
}

/// Queues one numbered to-device message for Bob's phone and returns its count.
fn send(services: &Services, n: u64) -> u64 {
	services.users.add_to_device_event(
		user_id!("@alice:localhost"),
		user_id!("@bob:localhost"),
		device_id!("PHONE"),
		"m.test",
		&json!({ "n": n }),
	)
}

/// Counts the messages Bob's phone receives when it syncs from `since`.
async fn delivered(services: &Services, since: u64) -> usize {
	let to = services.globals.current_count();

	services
		.users
		.get_to_device_events(
			user_id!("@bob:localhost"),
			device_id!("PHONE"),
			Some(since),
			Some(to),
		)
		.count()
		.await
}
