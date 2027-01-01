//! A scheduled federation record names the room's state as the event is
//! scheduled.
//!
//! Each room here is a timeline of its members' events.

use ruma::{EventId, OwnedEventId, RoomId, RoomVersionId, UserId, room_id, user_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::RawPduId;

use super::{
	super::super::{
		key::{Audience, audience},
		runner::Outcome,
	},
	record_key, step,
};
use crate::{
	Services,
	rooms::short::ShortStateHash,
	test_utils::{
		fixture, member_event, public_room, signed, state_pointer, timeline_event, timeline_room,
	},
};

// The create event and the join rules a member event of a `remote_room` cites.
type Cited = (OwnedEventId, OwnedEventId);

// An event of a room's timeline, with its position.
type Placed = (OwnedEventId, RawPduId);

#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_scheduled_record_names_the_rooms_state_when_scheduled() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, [_, (event, id)]) = remote_room(services, room).await?;
	let first = state_pointer(services, room);

	schedule(services, room, &event, id).await?;

	assert_eq!(
		recorded(services, id).await,
		Some((Audience::Room, first)),
		"the record names the room's state"
	);

	assert_eq!(step(services, id).await, Outcome::Handled(record_key(id)), "and runs");

	member(services, room, &cited, user_id!("@c:c.test"), "join").await?;
	schedule(services, room, &event, id).await?;

	let second = state_pointer(services, room);

	assert_ne!(second, first, "the join moved the room's state");
	assert_eq!(
		recorded(services, id).await,
		Some((Audience::Room, second)),
		"scheduled again, it names the room's state as it is then"
	);

	Ok(())
}

#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_failed_read_of_the_rooms_state_schedules_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (_, [_, (event, id)]) = remote_room(services, room).await?;

	services.db["roomid_shortstatehash"].insert(room, b"bad");

	let scheduled = schedule(services, room, &event, id).await;

	assert!(scheduled.is_err(), "an unreadable pointer refuses the schedule");
	assert_eq!(recorded(services, id).await, None, "staging no record");
	assert_eq!(services.obligations.unwritten_hints(), 0, "and hinting none");

	Ok(())
}

/// An event of another room is not scheduled.
///
/// A handshake can carry the ID of an event held in another room. Scheduled
/// under the handshake's room, that event would go to the handshake room's
/// servers.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_event_of_another_room_is_not_scheduled() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let other = room_id!("!other:localhost");

	remote_room(services, room).await?;

	let (_, [_, (event, id)]) = remote_room(services, other).await?;
	let scheduled = schedule(services, room, &event, id).await;

	assert!(scheduled.is_err(), "the schedule is refused");
	assert_eq!(recorded(services, id).await, None, "staging no record");

	Ok(())
}

/// Lays down a public v11 room joined by `@bob:localhost`, `@a:a.test` and
/// `@b:b.test`, whose joins are its last two events.
///
/// Each join is an event of the room's timeline, so the membership index and the
/// room's state agree on its servers. Its two remote joins are returned.
#[tracing::instrument(level = "debug", skip_all)]
async fn remote_room(services: &Services, room: &RoomId) -> Result<(Cited, [Placed; 2])> {
	let events = public_room(services, room)?;
	let [(create, _), _, (rules, _)] = events.clone();
	let cited = (create, rules);

	timeline_room(services, room, events).await?;

	let a = member(services, room, &cited, user_id!("@a:a.test"), "join").await?;
	let b = member(services, room, &cited, user_id!("@b:b.test"), "join").await?;

	Ok((cited, [a, b]))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn member(
	services: &Services,
	room: &RoomId,
	(create, rules): &Cited,
	user: &UserId,
	membership: &str,
) -> Result<Placed> {
	let event = member_event(room, user, membership, create, rules);
	let event = signed(services, &RoomVersionId::V11, event)?;
	let event_id = event.0.clone();
	let id = timeline_event(services, room, event).await?;

	Ok((event_id, id))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn schedule(services: &Services, room: &RoomId, event: &EventId, id: RawPduId) -> Result {
	services
		.obligations
		.schedule_federation(room, event, &id)
		.await
}

/// Reads the audience and the room state the outstanding record at `id` names.
///
/// `None` means that no record is outstanding there.
#[tracing::instrument(level = "debug", skip_all)]
async fn recorded(
	services: &Services,
	id: RawPduId,
) -> Option<(Audience, Option<ShortStateHash>)> {
	services.db["roomeffectpdu_obligation"]
		.get(&record_key(id))
		.await
		.ok()
		.map(|value| audience(&value))
}
