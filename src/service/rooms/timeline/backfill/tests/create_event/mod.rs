//! Backfill to the start of a version 12 room.
//!
//! The create event omits `room_id`, and its event ID determines the room's.

use std::pin::pin;

use futures::future::{Either, select};
use ruma::{OwnedEventId, RoomId, RoomVersionId, UserId, user_id};
use serde_json::{Value as JsonValue, json, value::to_raw_value};
use tuwunel_core::{Err, Result, config::Figment, utils::result::NotFound};
use tuwunel_matrix::PduCount;

use crate::{
	Service as _, Services,
	rooms::timeline::Backfilled,
	test_utils::{
		Followed, alice, asked, fixture, followed_room, leaves, loopback, remote_signed,
		set_membership, v12_create,
	},
};

const PEER: &str = "127.0.0.1:2";

/// Backfill places the create event of a version 12 room as the room's first
/// event, and never asks for that room's history again.
///
/// The room's state and its latest events stay as they were.
#[tokio::test]
async fn backfill_reaches_a_v12_create_event() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let Followed { room, create: (create_id, create), .. } = shared_room(services).await?;
	let before = standing(services, &room).await?;
	let outcome = backfill(services, &room, &create).await?;

	assert_eq!(outcome, Backfilled::Prepended);

	let (_, first) = services
		.timeline
		.first_item_in_room(&room)
		.await?;

	let stored = services.timeline.get_pdu_json(&create_id).await?;
	let outlier = services
		.timeline
		.outlier_pdu_exists(&create_id)
		.await;

	assert_eq!(first.event_id, create_id, "the room starts with its create event");
	assert_eq!(stored["room_id"].as_str(), Some(room.as_str()), "stored under its room");
	assert!(outlier.is_missing(), "the outlier row outlived the placement");
	assert_eq!(standing(services, &room).await?, before);

	backfill_from_start(services, &room).await?;

	assert!(!asked(services, PEER).await?, "a whole history was asked for again");

	Ok(())
}

#[tokio::test]
async fn a_v12_room_without_its_first_event_is_asked_about() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let Followed { room, .. } = shared_room(services).await?;

	backfill_from_start(services, &room).await?;

	assert!(asked(services, PEER).await?, "nobody was asked");

	Ok(())
}

#[tokio::test]
async fn another_rooms_create_event_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let Followed { room, key, .. } = followed_room(services, bob()).await?;
	let (other_id, other) = v12_create(&key, bob(), 9)?;
	let refused = backfill(services, &room, &other)
		.await
		.expect_err("another room's create event was taken")
		.to_string();

	assert!(refused.contains("is not the create event of"), "{refused}");
	let placed = services.timeline.get_pdu_id(&other_id).await;
	let held = services
		.timeline
		.outlier_pdu_exists(&other_id)
		.await;

	assert!(placed.is_missing(), "it was placed: {placed:?}");
	assert!(held.is_missing(), "it was stored: {held:?}");

	Ok(())
}

/// A pushed create event without a room is refused as it is parsed.
///
/// Taken there, it could be appended behind the room's newest event.
#[tokio::test]
async fn a_pushed_create_event_without_a_room_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let Followed { create: (_, create), .. } = followed_room(services, bob()).await?;
	let refused = services
		.event_handler
		.parse_incoming_pdu(&to_raw_value(&create)?)
		.await
		.expect_err("the push was parsed")
		.to_string();

	assert!(refused.contains("Invalid room_id in pdu"), "{refused}");

	Ok(())
}

/// One answer places at most as many events as were asked for.
///
/// The newest are taken, so what is left out is still older than the oldest
/// event held and is asked for again.
#[tokio::test]
async fn an_answer_is_cut_at_the_limit() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let sender = bob();
	let server = sender.server_name();
	let Followed { room, join, key, .. } = followed_room(services, sender).await?;
	let message = |depth: u64| {
		let event = json!({
			"type": "m.room.message",
			"content": { "msgtype": "m.text", "body": "history" },
			"room_id": room,
			"sender": sender,
			"origin_server_ts": depth,
			"depth": depth,
			"prev_events": [join],
			"auth_events": [join],
		});

		remote_signed(server, &key, &RoomVersionId::V12, event)
	};

	let history = (3..=103)
		.map(message)
		.collect::<Result<Vec<_>>>()?;

	let answer = history
		.iter()
		.map(|(_, event)| to_raw_value(event))
		.collect::<Result<_, _>>()?;

	let placed = services
		.timeline
		.backfill_pdus(&room, server, answer)
		.await;

	let oldest = services.timeline.get_pdu_id(&history[0].0).await;
	let next = services.timeline.get_pdu_id(&history[1].0).await;

	assert_eq!(placed, Ok(100));
	assert!(oldest.is_missing(), "the oldest event is past the limit");
	assert!(next.is_ok(), "the next one is within it: {next:?}");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn shared_room(services: &Services) -> Result<Followed> {
	let creator = UserId::parse(format!("@bob:{PEER}"))?;
	let followed = followed_room(services, &creator).await?;

	set_membership(services, &followed.room, alice(), "join".into()).await?;

	Ok(followed)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn standing(services: &Services, room: &RoomId) -> Result<(u64, Vec<OwnedEventId>)> {
	let snapshot = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let leaves = leaves(services, room).await;

	Ok((snapshot, leaves))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn backfill(services: &Services, room: &RoomId, event: &JsonValue) -> Result<Backfilled> {
	services
		.timeline
		.backfill_pdu(room, bob().server_name(), to_raw_value(event)?)
		.await
}

/// Asks for history as a user paging back past the room's oldest event does.
///
/// The fetcher answers requests only while its worker runs.
#[tracing::instrument(level = "debug", skip_all)]
async fn backfill_from_start(services: &Services, room: &RoomId) -> Result {
	let worker = services.fetcher.clone().worker();
	let backfill = services
		.timeline
		.backfill_if_required(room, PduCount::min());

	match select(pin!(backfill), worker).await {
		| Either::Left((outcome, _)) => outcome,
		| Either::Right(_) => Err!("the fetcher stopped"),
	}
}

fn bob() -> &'static UserId { user_id!("@bob:remote.example") }
