//! Tests the accessor's reads of a room's current state and of an event's state.
//!
//! The room holds each of its states in both stores, so a read over a manifold
//! version is compared with the same read over the equal legacy snapshot.

use std::collections::BTreeMap;

use ruma::{int, user_id};
use tuwunel_core::Result;

use crate::test_utils::{mixed_fixture, set_room_state};

#[tokio::test]
async fn power_levels_at_resolves_its_handle_once() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let accessor = &fixture.services.state_accessor;
	let expected = accessor
		.get_power_levels_at(mixed.legacy[1])
		.await?;

	let (resolved, levels) = accessor
		.resolutions(accessor.get_power_levels_at(mixed.manifold[1]))
		.await;

	let levels = levels?;

	assert_eq!(levels.users, expected.users, "the users' levels, from the create event");
	assert_eq!(levels.users_default, expected.users_default, "every other user's level");
	assert_eq!(resolved, 1, "the create and the power levels read by one resolution");

	Ok(())
}

#[tokio::test]
async fn read_power_levels_resolves_the_pointer_once() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	set_room_state(services, &mixed.room_id, mixed.manifold[1]).await;

	let (resolved, levels) = accessor
		.resolutions(accessor.read_power_levels(&mixed.room_id))
		.await;

	let (levels, read) = levels?;
	let creator = user_id!("@alice:localhost").to_owned();

	assert!(read.is_ok(), "an absent power levels event counts as read: {read:?}");
	assert_eq!(levels.users, BTreeMap::from([(creator, int!(100))]), "the creator's level");
	assert_eq!(levels.users_default, int!(0), "every other user's level");
	assert_eq!(resolved, 1, "the create and the power levels read by one resolution");

	Ok(())
}
