//! An append's appservice record names the room's state the event leaves.
//!
//! An install that moves the room's state, or keeps it knowingly, names that
//! state itself. The append reads the room's pointer for one that names none.

use std::iter::once;

use ruma::{
	EventId, RoomId, event_id,
	events::room::{message::RoomMessageEventContent, topic::RoomTopicEventContent},
	room_id, user_id,
};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_matrix::pdu::{PduBuilder, PduEvent, RawPduId};

use super::super::append::Install;
use crate::{
	Services,
	test_utils::{
		append_built, assert_appservice_state, bob, fixture, loaded_fixture, pdu_json,
		public_room, state_pointer, timeline_room, with_state_key,
	},
};

/// A local append's appservice record names the room's state once its write
/// commits.
///
/// A message keeps the state and a topic moves it. A bare event, as a knock's
/// fallback appends, installs nothing, and its room may have no state.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn every_install_names_the_rooms_state() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!named:localhost");

	timeline_room(services, room, public_room(services, room)?).await?;

	let first = state_pointer(services, room);
	let message = RoomMessageEventContent::text_plain("named");
	let message = append_built(services, room, PduBuilder::timeline(&message)).await?;

	assert_eq!(state_pointer(services, room), first, "the message moved the room's state");
	assert_appservice_state(
		services,
		&message,
		first,
		"a message's record names the state it keeps",
	)
	.await;

	let topic = PduBuilder::state("", &RoomTopicEventContent::new("named".into()));
	let topic = append_built(services, room, topic).await?;
	let second = state_pointer(services, room);

	assert!(second > first, "the topic kept the room's state");
	assert_appservice_state(services, &topic, second, "a topic's record names the state it sets")
		.await;

	let bare = event_id!("$bare:localhost");

	append_bare(services, room, message_at(room, bare)).await?;

	assert_eq!(state_pointer(services, room), second, "the bare event moved the room's state");
	assert_appservice_state(
		services,
		bare,
		second,
		"a bare event's record names the state the room has",
	)
	.await;

	let stateless = room_id!("!stateless:localhost");
	let bare = event_id!("$stateless:localhost");

	append_bare(services, stateless, message_at(stateless, bare)).await?;

	assert_appservice_state(services, bare, None, "and names nothing in a room without state")
		.await;

	Ok(())
}

/// The room's state is read for an install naming none whether or not a
/// registration may receive the event.
///
/// So one decision, made as the records are staged, settles whether the event
/// has an appservice record. Only a missing pointer reads as no state.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_unnamed_install_reads_the_pointer_without_a_receiver() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let timeline = &services.timeline;
	let room = room_id!("!named:localhost");
	let stateless = room_id!("!stateless:localhost");

	timeline_room(services, room, public_room(services, room)?).await?;

	let pointer = state_pointer(services, room);

	assert!(!services.appservice.may_receive(), "a registration may receive the event");
	assert!(pointer.is_some(), "the room has no state");
	let named = timeline
		.unnamed_state(room, &Install::Bare)
		.await?;

	let unnamed = timeline
		.unnamed_state(stateless, &Install::Bare)
		.await?;

	assert_eq!(named, pointer, "the room's pointer");
	assert_eq!(unnamed, None, "no state without a pointer");

	services.db["roomid_shortstatehash"].insert(room, b"bad");

	let unreadable = timeline.unnamed_state(room, &Install::Bare).await;

	assert!(unreadable.is_err(), "an unreadable pointer is no missing one: {unreadable:?}");

	Ok(())
}

/// A bare event is refused whole when the room's pointer cannot be read.
///
/// Stored with a record naming no state, it would go to appservices by the
/// membership at its run. The event is a remote user's join, whose preparation
/// creates that user, so the pointer is read before it.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_unreadable_pointer_refuses_a_bare_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!named:localhost");
	let bare = event_id!("$bare:localhost");
	let carol = user_id!("@carol:remote.example");
	let join = pdu_json(bare, room, carol, "m.room.member", &json!({"membership": "join"}));
	let join = with_state_key(join, carol.as_str());

	timeline_room(services, room, public_room(services, room)?).await?;
	services.db["roomid_shortstatehash"].insert(room, b"bad");

	let counted = services.globals.pending_count().end;
	let refused = append_bare(services, room, join).await;
	let stored = services.timeline.get_pdu_id(bare).await;

	assert!(refused.is_err(), "the event is appended");
	assert!(stored.is_missing(), "the event is stored");
	assert!(!services.users.exists(carol).await, "the refusal created its user");
	assert_eq!(services.globals.pending_count().end, counted, "the refusal took a count");

	Ok(())
}

/// Appends `event`, which installs no state.
///
/// The room's short ID is created first if it has none, as an append refuses a
/// room without one.
#[tracing::instrument(level = "debug", skip_all)]
async fn append_bare(services: &Services, room: &RoomId, event: JsonValue) -> Result<RawPduId> {
	let pdu: PduEvent = from_value(event.clone())?;
	let _shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.append_pdu(&pdu, from_value(event)?, once(&*pdu.event_id), &state_lock)
		.await
}

fn message_at(room: &RoomId, event_id: &EventId) -> JsonValue {
	let content = json!({"msgtype": "m.text", "body": "bare"});

	pdu_json(event_id, room, bob(), "m.room.message", &content)
}
