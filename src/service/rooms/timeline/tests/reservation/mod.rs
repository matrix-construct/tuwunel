//! Reserving a short room ID leaves the hashed room ID available.
//!
//! A short ID left by a create that never committed is an abandoned
//! reservation, which the same create takes over under the same room ID. The
//! room is occupied once its create is placed, or once a join installs its
//! state with the create stored only as an outlier.

use std::time::Duration;

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId,
	OwnedRoomId, RoomId, RoomVersionId, UserId, api::error::ErrorKind, events::TimelineEventType,
	room_id, serde::Raw, uint, user_id,
};
use serde_json::{from_value, json, to_value, to_vec};
use tokio::{
	spawn,
	time::{sleep, timeout},
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::{
	StateKey,
	pdu::{PduBuilder, SENDER_DEVICE, into_outgoing_federation},
};

use crate::{Services, rooms::timeline::Collision, test_utils::fixture};

/// Time given a spawned create to reach its room's lock, and the timeout for
/// taking the placeholder's lock.
const SETTLE: Duration = Duration::from_millis(500);

/// A create over an abandoned reservation of its room ID takes the room under
/// that ID.
///
/// Repeated once the create has committed, it is refused as in use.
#[tokio::test]
async fn an_abandoned_reservation_is_taken_over_by_its_create() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@creator:localhost");
	let fixed = MilliSecondsSinceUnixEpoch(uint!(1));
	let expected = reserve_hashed_room(services, creator, fixed).await?;
	let created = create_expected(services, creator, fixed, &expected).await?;
	let repeated = create_expected(services, creator, fixed, &expected).await;

	assert!(names(&expected, &created), "the room under its ID");
	assert!(
		services
			.state
			.get_room_shortstatehash(&expected)
			.await
			.is_ok(),
		"created"
	);

	assert!(
		repeated.is_err_and(|error| error.kind() == ErrorKind::RoomInUse),
		"the committed room refuses its create again"
	);

	Ok(())
}

/// A server-timed create's collision retry keeps the room ID over an abandoned
/// reservation.
///
/// Over the committed room it adds a nonce.
#[tokio::test]
async fn the_collision_retry_keeps_an_abandoned_reservations_id() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@creator:localhost");
	let fixed = MilliSecondsSinceUnixEpoch(uint!(2));
	let expected = reserve_hashed_room(services, creator, fixed).await?;
	let timeline = &services.timeline;
	let created = timeline
		.build_and_append_create_pdu_with(content(), creator, Some(fixed), Collision::Retry)
		.await?;

	let retried = timeline
		.build_and_append_create_pdu_with(content(), creator, Some(fixed), Collision::Retry)
		.await?;

	assert!(names(&expected, &created), "no nonce over the reservation");
	assert_ne!(retried, created, "a nonce over the committed room");

	Ok(())
}

/// A room whose state is installed refuses the identical create.
///
/// A join leaves the room so with its create stored only as an outlier. The
/// collision retry adds a nonce over it instead.
#[tokio::test]
async fn an_installed_room_refuses_its_create() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@creator:localhost");
	let fixed = MilliSecondsSinceUnixEpoch(uint!(3));
	let expected = reserve_hashed_room(services, creator, fixed).await?;

	services.db["roomid_shortstatehash"].insert(&expected, 1_u64.to_be_bytes());

	let refused = create_expected(services, creator, fixed, &expected).await;

	assert!(
		refused.is_err_and(|error| error.kind() == ErrorKind::RoomInUse),
		"the installed room refuses its create"
	);

	let retried = services
		.timeline
		.build_and_append_create_pdu_with(content(), creator, Some(fixed), Collision::Retry)
		.await?;

	assert!(!names(&expected, &retried), "a nonce over the installed room");

	Ok(())
}

/// A create waiting on its room's state lock leaves the placeholder's lock free.
///
/// A room upgrade holds its old room's state lock while its own create takes
/// the placeholder's; a create hashing to that room, waiting on it, must leave
/// the placeholder free.
#[tokio::test]
async fn a_create_waits_on_its_room_holding_no_placeholder() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@creator:localhost");
	let fixed = MilliSecondsSinceUnixEpoch(uint!(4));
	let expected = reserve_hashed_room(services, creator, fixed).await?;
	let upgrading = services.state.mutex.lock(&expected).await;
	let creating = spawn({
		let services = services.clone();
		let expected = expected.clone();

		async move { create_expected(&services, creator, fixed, &expected).await }
	});

	sleep(SETTLE).await;

	let freed = timeout(SETTLE, services.state.mutex.lock(placeholder())).await;

	assert!(freed.is_ok(), "the placeholder free while the create waits on its room");

	drop((freed, upgrading));
	let created = creating.await??;

	assert!(names(&expected, &created), "the create through once the room's lock frees");

	Ok(())
}

/// Reserves the short ID of the room a create with [`content`] at `timestamp`
/// hashes to, returning that room's ID.
///
/// The create is built and hashed but never stored, as one whose write never
/// committed leaves its reservation.
async fn reserve_hashed_room(
	services: &Services,
	creator: &UserId,
	timestamp: MilliSecondsSinceUnixEpoch,
) -> Result<OwnedRoomId> {
	let room = placeholder();
	let state_lock = services.state.mutex.lock(room).await;
	let builder = PduBuilder {
		event_type: TimelineEventType::RoomCreate,
		content: Raw::new(&content())?,
		state_key: Some(StateKey::new()),
		timestamp: Some(timestamp),
		..PduBuilder::default()
	};

	let (pdu, _) = services
		.timeline
		.create_hash_and_sign_event(builder, creator, room, &state_lock)
		.await?;

	let _reserved = services
		.short
		.get_or_create_shortroomid(&pdu.room_id)
		.await?;

	Ok(pdu.room_id)
}

async fn create_expected(
	services: &Services,
	creator: &UserId,
	timestamp: MilliSecondsSinceUnixEpoch,
	expected: &RoomId,
) -> Result<OwnedEventId> {
	services
		.timeline
		.build_and_append_create_pdu(content(), creator, Some(timestamp), Some(expected.as_str()))
		.await
}

fn content() -> CanonicalJsonObject {
	[("room_version".into(), CanonicalJsonValue::String("12".into()))].into()
}

fn names(room: &RoomId, create: &EventId) -> bool {
	room.as_str().strip_prefix('!') == Some(create.localpart())
}

/// The room ID a hashed create is built under before its own is known.
fn placeholder() -> &'static RoomId { room_id!("!thiswillbereplaced") }

#[tokio::test]
async fn local_size_ignores_private_unsigned() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let creator = user_id!("@creator:localhost");
	let room = placeholder();
	let lock = services.state.mutex.lock(room).await;
	let build = async |pad, unsigned| {
		let content = CanonicalJsonObject::from([
			("room_version".into(), "12".into()),
			("pad".into(), "a".repeat(pad).into()),
		]);

		let builder = PduBuilder {
			event_type: TimelineEventType::RoomCreate,
			content: Raw::new(&content)?,
			state_key: Some(StateKey::new()),
			timestamp: Some(MilliSecondsSinceUnixEpoch(uint!(1))),
			unsigned,
			..PduBuilder::default()
		};

		services
			.timeline
			.create_hash_and_sign_event(builder, creator, room, &lock)
			.await
	};

	let size =
		|event| to_vec(&into_outgoing_federation(event, &RoomVersionId::V12)).map(|v| v.len());

	let empty = size(build(0, None).await?.1)?;
	let pad = 65_536_usize.checked_sub(empty).unwrap();

	for device in [Some(json!("D")), Some(json!(null)), None] {
		let unsigned = device.map(|id| json!({"transaction_id": "t", (SENDER_DEVICE): id}));
		let metadata = unsigned.clone().map(from_value).transpose()?;
		let (pdu, stored) = build(pad, metadata).await?;

		assert!(names(&pdu.room_id, &pdu.event_id));
		assert_eq!(stored["event_id"].as_str(), Some(pdu.event_id.as_str()));
		assert_eq!(stored["room_id"].as_str(), Some(pdu.room_id.as_str()));
		assert_eq!(stored.get("unsigned").map(to_value).transpose()?, unsigned);
		assert_eq!(size(stored)?, 65_536);
	}

	let result = build(pad.checked_add(1).unwrap(), None).await;

	assert_eq!(result.unwrap_err().kind(), ErrorKind::TooLarge);
	Ok(())
}
