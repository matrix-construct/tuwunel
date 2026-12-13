//! Only the server marks a pusher activated: a client-sent `activated` is
//! neither stored nor listed back.
//!
//! A Web Push pusher's activation records the client's acknowledgement, so a
//! flag the client posts itself would claim one it never made.

use serde_json::{Value as JsonValue, from_slice, from_value, json};
use tuwunel_core::{Result, config::Figment};

use super::device_for as device;
use crate::test_utils::{alice, create_devices, fixture};

const PUSHKEY: &str = "activated-pushkey";

/// A registration posted with `activated` stores and lists the pusher without
/// it.
///
/// The row is read raw too, since a reader that fills the flag itself would
/// hide a stored one.
#[tokio::test]
async fn client_activated_is_neither_stored_nor_listed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let action = from_value(json!({
		"kind": "http",
		"app_id": "org.example.app",
		"pushkey": PUSHKEY,
		"app_display_name": "Tuwunel Test",
		"device_display_name": "Phone",
		"lang": "en",
		"data": { "url": "https://push.example.org/_matrix/push/v1/notify" },
		"activated": true,
	}))?;

	create_devices(&services.users, alice(), &[device(alice())]).await?;
	services
		.pusher
		.set_pusher(alice(), device(alice()), &action)
		.await?;

	let row = services.db["senderkey_pusher"]
		.qry(&(alice(), PUSHKEY))
		.await?;

	let row: JsonValue = from_slice(&row)?;
	let pushers = services.pusher.get_pushers(alice()).await;

	assert!(row.get("activated").is_none(), "the row has no activated key: {row}");
	assert_eq!(pushers.len(), 1, "the pusher is stored");
	assert_eq!(pushers[0].activated, None, "the listed pusher is not activated");

	Ok(())
}
