#![cfg(test)]

use futures::StreamExt;
use serde_json::Value;
use tuwunel_core::{
	Result, err,
	ruma::{UserId, presence::PresenceState},
};
use tuwunel_service::Services;

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

#[test]
fn optional_presence_preserves_data_errors() -> Result {
	maintain("presence-optional", [], exercise)
}

#[tracing::instrument(level = "trace", skip(services))]
async fn exercise(services: &Services) -> Result {
	let user_id =
		UserId::parse_with_server_name("presence-reader", services.globals.server_name())?;

	let index = &services.db["userid_presenceid"];
	let payload = &services.db["presenceid_presence"];
	let count = 1_u64.to_be_bytes();
	let key = [count.as_slice(), user_id.as_bytes()].concat();
	let absent = services
		.presence
		.get_presence_optional(&user_id)
		.await?;

	absent
		.is_none()
		.then_some(())
		.ok_or_else(|| err!("missing presence index did not return None"))?;

	index.insert(user_id.as_bytes(), count);

	services
		.presence
		.get_presence_optional(&user_id)
		.await
		.is_err()
		.then_some(())
		.ok_or_else(|| err!("dangling presence index did not return an error"))?;

	let stored = br#"{"state":"unavailable","currently_active":false,"last_active_ts":0,"status_msg":"away"}"#;

	payload.insert(&key, stored);

	let event = services
		.presence
		.get_presence_optional(&user_id)
		.await?
		.ok_or_else(|| err!("stored presence did not return Some"))?;

	(event.sender == user_id
		&& event.content.presence == PresenceState::Unavailable
		&& event.content.currently_active == Some(false)
		&& event.content.status_msg.as_deref() == Some("away"))
	.then_some(())
	.ok_or_else(|| err!("stored presence fields changed"))?;

	payload.insert(&key, b"{");

	services
		.presence
		.get_presence_optional(&user_id)
		.await
		.is_err()
		.then_some(())
		.ok_or_else(|| err!("corrupt presence payload did not return an error"))?;

	payload.insert(&key, stored);
	index.insert(user_id.as_bytes(), b"\x01");

	services
		.presence
		.get_presence_optional(&user_id)
		.await
		.is_err()
		.then_some(())
		.ok_or_else(|| err!("corrupt presence index did not return an error"))?;

	window_bounds(services, &user_id, stored).await;
	wire_update(services, &user_id)?;
	busy_under_its_unstable_name(services).await
}

async fn window_bounds(services: &Services, user_id: &UserId, stored: &[u8]) {
	let payload = &services.db["presenceid_presence"];
	let base = 1_u64 << 63;
	let counts = [base + 254, base + 255, base + 256, base + 257, u64::MAX];

	for count in counts {
		let key = [count.to_be_bytes().as_slice(), user_id.as_bytes()].concat();

		payload.insert(&key, stored);
	}

	let invalid = [(base + 256).to_be_bytes().as_slice(), b"invalid"].concat();

	payload.insert(&invalid, stored);

	let cases: &[(u64, Option<u64>, &[u64])] = &[
		(base + 254, Some(base + 256), &counts[1..3]),
		(base + 255, Some(base + 256), &counts[2..3]),
		(base + 255, None, &counts[2..]),
		(base + 256, Some(base + 256), &[]),
		(base + 257, Some(base + 255), &[]),
		(u64::MAX - 1, Some(u64::MAX), &counts[4..]),
		(u64::MAX, None, &[]),
	];

	for &(since, to, expected) in cases {
		let rows: Vec<_> = services
			.presence
			.presence_since(since, to)
			.map(|(user_id, count, bytes)| (user_id.to_owned(), count, bytes.to_owned()))
			.collect()
			.await;

		assert!(
			rows.iter()
				.map(|(_, count, _)| count)
				.eq(expected)
		);

		assert!(
			rows.iter()
				.all(|(user, _, bytes)| user == user_id && bytes == stored)
		);
	}
}

fn wire_update(services: &Services, user_id: &UserId) -> Result {
	let stored = br#"{"state":"unavailable","currently_active":false,"last_active_ts":18446744073709551615,"status_msg":"away"}"#;
	let update = services
		.presence
		.from_json_bytes_to_update(stored, user_id)?;

	assert_eq!(update.user_id, user_id);
	assert_eq!(update.presence, PresenceState::Unavailable);
	assert!(!update.currently_active);
	assert_eq!(update.status_msg.as_deref(), Some("away"));
	assert_eq!(u64::from(update.last_active_ago), 0);
	services
		.presence
		.from_json_bytes_to_update(b"{", user_id)
		.expect_err("invalid presence JSON must fail");

	Ok(())
}

/// A busy user is stored, served and federated under the MSC3026 name.
///
/// Clients send either of the two names, and rows of older versions hold the
/// short one.
#[tracing::instrument(level = "trace", skip(services))]
async fn busy_under_its_unstable_name(services: &Services) -> Result {
	const UNSTABLE: &str = "org.matrix.msc3026.busy";

	let user_id =
		UserId::parse_with_server_name("presence-busy", services.globals.server_name())?;

	for name in [UNSTABLE, "busy"] {
		services
			.presence
			.set_presence_for_device(&user_id, None, &PresenceState::from(name), None)
			.await?;

		let served = services.presence.get_presence(&user_id).await?;
		let count = services.db["userid_presenceid"]
			.get(user_id.as_bytes())
			.await?;

		let key = [&*count, user_id.as_bytes()].concat();
		let row = services.db["presenceid_presence"]
			.get(&key)
			.await?;

		let row: Value = serde_json::from_slice(&row)?;

		assert_eq!(served.content.presence.as_str(), UNSTABLE, "set as {name}");
		assert_eq!(served.content.currently_active, Some(true), "set as {name}");
		assert_eq!(row["state"], UNSTABLE, "set as {name}");
	}

	let old =
		br#"{"state":"busy","currently_active":false,"last_active_ts":0,"status_msg":null}"#;

	let update = services
		.presence
		.from_json_bytes_to_update(old, &user_id)?;

	assert_eq!(update.presence.as_str(), UNSTABLE);

	Ok(())
}
