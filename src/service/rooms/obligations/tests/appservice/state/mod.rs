//! An appservice record names the room state its event leaves, and its run reads
//! the room's membership in that state.
//!
//! A run finds the room still in that state and reads the membership index, or
//! finds it moved on and reads the state's own members. Each room is laid down
//! before any appservice is registered, so the message sent then stages the
//! first record of its lane.

use ruma::{
	RoomId, UserId,
	api::appservice::Namespaces,
	events::room::{message::RoomMessageEventContent, topic::RoomTopicEventContent},
	room_id, user_id,
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::{PduBuilder, RawPduId};

use super::{
	super::{
		super::{
			key::{appservice, lane},
			runner::Outcome,
		},
		Cited, assert_keeps, built, member, opened,
		worker::step_parked,
	},
	queued, record_key, register, step, users,
};
use crate::{
	Services,
	test_utils::{loaded_fixture, state_pointer},
};

/// An appservice whose bridged member joins between an event and its run does
/// not receive the event.
///
/// It had no user in the room at the event, which can be hidden from it. One of
/// its users that had left by then does not count.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_bridged_member_joining_after_the_event_does_not_receive_it() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!bridged:localhost");
	let cited = opened(services, room).await?;

	member(services, room, &cited, user_id!("@bridge_w:localhost"), "leave").await?;

	let id = bridged_message(services, room, ghosts()).await?;
	let joins = member(services, room, &cited, bridged(), "join");
	let (outcome, joined) = step_parked(services, lane(&record_key(id)), joins).await;

	joined?;
	assert_handed(services, id, &outcome, &[], "its appservice had no user in the room").await
}

/// Asserts that a record's step ended with its event queued for `appservices`
/// alone.
///
/// A run that parks its record ends too, with none queued. `why` tells the case.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_handed(
	services: &Services,
	id: RawPduId,
	outcome: &Outcome,
	appservices: &[&str],
	why: &str,
) -> Result {
	assert_eq!(*outcome, Outcome::Handled(record_key(id)), "the run ends");
	assert_eq!(queued(services, id).await?, appservices, "{why}");

	Ok(())
}

/// An appservice whose bridged member leaves between an event and its run
/// receives the event.
///
/// It had a user in the room at the event, and nothing else tells it what it
/// missed.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_bridged_member_leaving_after_the_event_still_receives_it() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	assert_outlives_departure(&fixture.services, bridged(), ghosts()).await
}

/// Asserts that the `bridge` appservice receives a message whose run finds
/// `user`, its only user in the room, gone.
///
/// `user` was joined at the message and leaves while the run is parked.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_outlives_departure(
	services: &Services,
	user: &UserId,
	namespaces: Namespaces,
) -> Result {
	let room = room_id!("!bridged:localhost");
	let (cited, _, id) = joined_message(services, room, user, namespaces).await?;
	let leaves = member(services, room, &cited, user, "leave");
	let (outcome, left) = step_parked(services, lane(&record_key(id)), leaves).await;

	left?;
	assert_handed(services, id, &outcome, &["bridge"], "its user was in the room").await
}

/// Lays down a room `user` joins, then sends a message as [`bridged_message`]
/// does.
///
/// It returns what a later member event cites, the join's position and the
/// message's.
#[tracing::instrument(level = "debug", skip_all)]
async fn joined_message(
	services: &Services,
	room: &RoomId,
	user: &UserId,
	namespaces: Namespaces,
) -> Result<(Cited, RawPduId, RawPduId)> {
	let cited = opened(services, room).await?;
	let (_, joined) = member(services, room, &cited, user, "join").await?;
	let id = bridged_message(services, room, namespaces).await?;

	Ok((cited, joined, id))
}

/// An appservice whose own user leaves between an event and its run receives the
/// event, though it claims no other user.
///
/// Its own user is asked for by name, as no walk of the members looks for one
/// when no user namespace is claimed.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_appservices_own_user_leaving_after_the_event_still_receives_it() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let own = user_id!("@bridge_bot:localhost");

	assert_outlives_departure(&fixture.services, own, Namespaces::new()).await
}

/// A room still in the state a record names gives its membership from the index.
///
/// No member's event is read, so one that cannot be read holds nothing back.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_unmoved_rooms_interest_reads_no_members_event() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!bridged:localhost");
	let (_, unreadable, id) = joined_message(services, room, bridged(), ghosts()).await?;

	services.db["pduid_pdu"].remove(&unreadable);

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, &["bridge"], "no member's event is read").await
}

/// A room that has moved on gives a record's membership from its state alone.
///
/// The membership index speaks for the room as it is now, so a fault in it does
/// not hold the record back.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_moved_rooms_interest_needs_no_index() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!bridged:localhost");
	let (cited, _, id) = joined_message(services, room, bridged(), ghosts()).await?;

	member(services, room, &cited, bridged(), "leave").await?;

	let unreadable = [room.as_bytes(), &[0xFF], b"bad user"].concat();

	services.db["roomuserid_joined"].insert(&unreadable, b"");

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, &["bridge"], "the index is not needed").await
}

/// A bridged member's event that cannot be read parks the message's record
/// whole.
///
/// The message is queued for no appservice, and the parked record names its
/// state still, for the retry.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_failed_read_of_a_bridged_member_parks_the_record() -> Result {
	let Some(fixture) = loaded_fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!bridged:localhost");
	let (_, unreadable, id) = joined_message(services, room, bridged(), ghosts()).await?;
	let version = state_pointer(services, room);
	let topic = PduBuilder::state("", &RoomTopicEventContent::new("moved".into()));

	services.db["pduid_pdu"].remove(&unreadable);
	built(services, room, topic).await?;

	assert!(state_pointer(services, room) > version, "the topic moved the room's state");

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, &[], "a failed run queues nothing").await?;
	assert_keeps(services, &record_key(id), &appservice(version)).await;

	Ok(())
}

/// Registers the `bridge` appservice with `namespaces` and returns the position
/// of a message from `@bob:localhost`.
///
/// Only the room's membership can make the message concern `bridge`.
#[tracing::instrument(level = "debug", skip_all)]
async fn bridged_message(
	services: &Services,
	room: &RoomId,
	namespaces: Namespaces,
) -> Result<RawPduId> {
	register(services, "bridge", namespaces).await?;

	let message = RoomMessageEventContent::text_plain("bridged");

	built(services, room, PduBuilder::timeline(&message)).await
}

fn ghosts() -> Namespaces { users("@bridge_.*:localhost") }

fn bridged() -> &'static UserId { user_id!("@bridge_x:localhost") }
