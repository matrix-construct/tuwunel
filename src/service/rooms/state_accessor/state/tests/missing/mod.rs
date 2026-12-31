//! Reads of a handle without a version, whatever the legacy store holds under it.
//!
//! One handle has a readable legacy snapshot, which a read that fell back to it
//! would answer from. The other has nothing, as a lost state has.

use futures::StreamExt;
use ruma::{
	CanonicalJsonObject,
	events::{StateEventType, room::member::MembershipState},
	user_id,
};
use tuwunel_core::Result;

use super::{UNSAVED, room};
use crate::test_utils::{fixture, missed, missed_once, store_unplaced_state, without_admin_room};

/// A handle without a version is an error to a strict point or type read, even
/// where a legacy snapshot is stored under it.
///
/// Read as a state without the tuple, it would show a joined user as gone. The
/// read must fail as well for a user whose state key has no short ID.
#[tokio::test]
async fn a_state_with_no_version_misses_point_and_type_reads() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (create, member) = (&StateEventType::RoomCreate, &StateEventType::RoomMember);
	let (alice, stranger) = (user_id!("@alice:localhost"), user_id!("@new:localhost"));

	let unplaced = store_unplaced_state(services, room()).await?;

	for handle in [unplaced, UNSAVED] {
		let shorteventid = accessor
			.state_get_shortid(handle, create, "")
			.await;

		let content: Result<Option<CanonicalJsonObject>> = accessor
			.try_state_get_content(handle, create, "")
			.await;

		let tried = accessor.try_user_membership(handle, alice).await;
		let unregistered = accessor
			.try_user_membership(handle, stranger)
			.await;

		let membership = accessor.user_membership(handle, alice).await;
		let contained = accessor.state_contains(handle, create, "").await;
		let of_type: Vec<_> = accessor
			.state_keys_with_shortids(handle, member)
			.collect()
			.await;

		let state_keys: Vec<_> = accessor
			.state_keys(handle, member)
			.collect()
			.await;

		assert!(missed(&shorteventid), "{handle}'s create event: {shorteventid:?}");
		assert!(missed(&content), "{handle}'s create content: {content:?}");
		assert!(missed(&tried), "{handle}'s membership of Alice: {tried:?}");
		assert!(missed(&unregistered), "{handle}'s membership of a stranger: {unregistered:?}");
		assert!(missed_once(&of_type), "{handle}'s members are not one error: {of_type:?}");
		assert!(!contained, "{handle} holds a create event");
		assert_eq!(membership, MembershipState::Leave, "Alice's membership at {handle}");
		assert!(state_keys.is_empty(), "{handle} has members: {state_keys:?}");
	}

	Ok(())
}

/// A handle without a version is one error to each strict read of a whole state.
///
/// The legacy snapshot under one of the handles is complete, so a fallback would
/// return both of its events.
#[tokio::test]
async fn a_state_with_no_version_misses_full_reads() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	let unplaced = store_unplaced_state(services, room()).await?;

	for handle in [unplaced, UNSAVED] {
		let keyed: Vec<_> = accessor.state_full_keyed(handle).collect().await;
		let complete = accessor.state_full_keyed_complete(handle).await;
		let keyless: Vec<_> = accessor
			.state_full_shorteventids(handle)
			.collect()
			.await;

		assert!(missed_once(&keyed), "{handle}'s keyed read is not one error: {keyed:?}");
		assert!(missed_once(&keyless), "{handle}'s keyless read is not one error: {keyless:?}");
		assert!(missed(&complete), "{handle}'s complete read: {complete:?}");
	}

	Ok(())
}
