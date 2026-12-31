//! Checks the references of events built in room versions 1 and 2.
//!
//! Such a reference pairs the ID of the event it names with that event's hash.
//! The signature covers both, so other servers refuse an event signed in any
//! other form.

use futures::TryStreamExt;
use ruma::{
	OwnedEventId, RoomId, RoomVersionId,
	events::{
		StateEventType,
		room::{create::RoomCreateEventContent, join_rules::JoinRule},
	},
	room_id,
	signatures::Verified,
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::into_outgoing_federation;

use super::{RoomMutexGuard, at_write::text};
use crate::{
	Services,
	test_utils::{alice, created_room, fixture, leaves, send},
};

/// An event sent to a room version 1 or 2 room verifies in its federation form.
///
/// Its signature covers the hashes in its references, so a reference signed in
/// any other form than it is sent in makes other servers drop the event.
#[tokio::test]
async fn an_event_in_a_legacy_room_verifies_as_sent() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rooms = [
		(room_id!("!first:localhost"), RoomVersionId::V1),
		(room_id!("!second:localhost"), RoomVersionId::V2),
	];

	for (room, version) in rooms {
		let state_lock = services.state.mutex.lock(room).await;

		create_room(services, room, &version, &state_lock).await?;

		let sent = send(services, room, alice(), text("hi"), &state_lock).await?;
		let stored = services.timeline.get_pdu_json(&sent).await?;
		let wire = into_outgoing_federation(stored, &version);
		let verified = services
			.server_keys
			.verify_event_no_fetch(&wire, &version)
			.await?;

		assert_eq!(verified, Verified::All, "{version}");
	}

	Ok(())
}

// The guard must belong to `room`.
#[tracing::instrument(level = "debug", skip_all)]
async fn create_room(
	services: &Services,
	room: &RoomId,
	version: &RoomVersionId,
	state_lock: &RoomMutexGuard,
) -> Result {
	let creator = alice();
	let create = RoomCreateEventContent {
		room_version: version.clone(),
		..RoomCreateEventContent::new_v1(creator.to_owned())
	};

	created_room(services, room, creator, &create, JoinRule::Invite, state_lock).await
}

/// The auth chain of an event in a room version 1 room is followed.
///
/// The walk reads the stored references, which carry hashes there. An unreadable
/// one would leave state resolution with an incomplete chain.
#[tokio::test]
async fn a_legacy_auth_chain_is_followed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, version) = (room_id!("!chain:localhost"), RoomVersionId::V1);
	let state_lock = services.state.mutex.lock(room).await;

	create_room(services, room, &version, &state_lock).await?;

	let accessor = &services.state_accessor;
	let create = accessor
		.room_state_get_id(room, &StateEventType::RoomCreate, "")
		.await?;

	let join = accessor
		.room_state_get_id(room, &StateEventType::RoomMember, alice().as_str())
		.await?;

	let rules = leaves(services, room).await;
	let chain: Vec<OwnedEventId> = services
		.auth_chain
		.event_ids_iter(room, &version, rules.iter().map(AsRef::as_ref))
		.try_collect()
		.await?;

	assert_eq!(chain, [create, join]);

	Ok(())
}
