#![cfg(test)]

use futures::{Stream, StreamExt};
use serde_json::json;
use tuwunel_core::{
	Result, err, ruma::profile::ProfileFieldName, smallvec::SmallVec, utils::BoolExt,
};
use tuwunel_service::{Services, profile::ProfileChange};

use self::{
	client::{Client, register},
	fixture::boot,
};

mod client;
mod fixture;

#[path = "client/profile.rs"]
mod profile;

#[path = "client/put.rs"]
mod put;

#[path = "client/query.rs"]
mod query;

#[path = "client/get.rs"]
mod get;

#[path = "client/member_events.rs"]
mod member_events;

// Each write in this test logs a single field.
type Fields = SmallVec<[ProfileFieldName; 1]>;

const TOKEN: &str = "profile-fanout-idempotent-test-access-token";

/// Drives a global profile write that restores what every joined room already
/// holds.
///
/// Such a write is a change to nobody else, so no room gets a member event or
/// a change row for it. The writer's own devices still get a change row, and a
/// write that does change the value still gets exactly one member event.
#[test]
fn restoring_a_profile_value_emits_no_member_event() -> Result {
	boot("profile-fanout-idempotent", [], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let user_id = register(services, "fanoutowner", TOKEN).await?;
	let owner = Client { services, base, token: TOKEN };
	let room = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let joined = owner.member_events(&room).await?;

	let displayname = services.profile.displayname(&user_id).await?;
	let before = services.globals.current_count();

	owner.rename(&user_id, &displayname).await?;

	let restored = owner.member_events(&room).await?;

	BoolExt::ok_or_else(restored == joined, || {
		err!("restoring the display name grew the member events from {joined} to {restored}")
	})?;

	let changes = services
		.profile
		.profile_changed(&user_id, before, None);

	expect_logged(changes, &[ProfileFieldName::DisplayName], "restoring for the owner").await?;

	let changes = services
		.profile
		.room_profile_changed(&room, before, None);

	expect_logged(changes, &[], "restoring for the room").await?;

	let before_rename = services.globals.current_count();

	owner.rename(&user_id, "renamed").await?;

	let renamed = owner.member_events(&room).await?;

	BoolExt::ok_or_else(renamed == joined.saturating_add(1), || {
		err!("changing the display name grew the member events from {joined} to {renamed}")
	})?;

	let changes = services
		.profile
		.room_profile_changed(&room, before_rename, None);

	expect_logged(changes, &[ProfileFieldName::DisplayName], "renaming for the room").await
}

async fn expect_logged(
	changes: impl Stream<Item = ProfileChange<'_>>,
	expected: &[ProfileFieldName],
	subject: &str,
) -> Result {
	let logged: Fields = changes
		.map(|(_, field)| field.into())
		.collect()
		.await;

	BoolExt::ok_or_else(logged.as_slice() == expected, || {
		err!("{subject} logged {logged:?}, expected {expected:?}")
	})
}
