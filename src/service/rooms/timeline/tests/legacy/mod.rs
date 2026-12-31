//! Checks the references of events built in room versions 1 and 2.
//!
//! Such a reference pairs the ID of the event it names with that event's hash.
//! The signature covers both, so other servers refuse an event signed in any
//! other form.

use futures::TryStreamExt;
use ruma::{
	CanonicalJsonValue, EventId, OwnedEventId, RoomId, RoomVersionId, event_id,
	events::{
		StateEventType,
		room::{create::RoomCreateEventContent, join_rules::JoinRule},
	},
	room_id,
	signatures::Verified,
};
use serde_json::json;
use tuwunel_core::{Result, config::Figment, utils::IterStream};
use tuwunel_matrix::pdu::{into_outgoing_federation, legacy_reference};

use super::{RoomMutexGuard, at_write::text};
use crate::{
	Services,
	test_utils::{alice, created_room, damage_root, fixture, leaves, send},
};

/// An event sent to a room version 1 or 2 room verifies in its federation form,
/// and names each event it references with that event's hash.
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

		let pdu = services.timeline.get_pdu(&sent).await?;
		let lists = [("prev_events", &*pdu.prev_events), ("auth_events", &*pdu.auth_events)];

		for (field, named) in lists {
			let references = references_to(services, named, &version).await?;

			assert!(!references.is_empty(), "{version} {field}");
			assert_eq!(wire[field], references, "{version} {field}");
		}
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

#[tracing::instrument(level = "debug", skip_all)]
async fn references_to(
	services: &Services,
	event_ids: &[OwnedEventId],
	version: &RoomVersionId,
) -> Result<Vec<CanonicalJsonValue>> {
	event_ids
		.iter()
		.try_stream()
		.and_then(async |event_id| {
			let event = services.timeline.get_pdu_json(event_id).await?;

			legacy_reference(event_id, Some(event), version)
		})
		.try_collect()
		.await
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

/// A reference to an event this server does not hold has an empty hash.
///
/// One to an event whose row does not decode is an error instead, and so is one
/// to a timeline position that has lost its event.
#[tokio::test]
async fn only_an_event_not_held_has_an_empty_hash() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!damaged:localhost");
	let absent = event_id!("$absent:remote.test");
	let unreadable = event_id!("$unreadable:remote.test");
	let lost = event_id!("$lost:remote.test");
	let expected = json!([[absent, { "sha256": "" }]]);
	let _short_id = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	services.db["eventid_outlierpdu"].insert(unreadable, b"{");
	damage_root(services, room, lost).await?;

	assert_eq!(reference_to(services, absent).await?, CanonicalJsonValue::try_from(expected)?);

	for damaged in [unreadable, lost] {
		reference_to(services, damaged)
			.await
			.expect_err("the event is damaged");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn reference_to(services: &Services, event_id: &EventId) -> Result<CanonicalJsonValue> {
	services
		.timeline
		.legacy_references(&[event_id.to_owned()], &RoomVersionId::V1)
		.await
}
