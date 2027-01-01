//! A federation record names the room state its event leaves, or the room's as
//! the event is scheduled, and its run takes the servers of that state.
//!
//! A run finds the room still in that state and reads the membership index, or
//! finds it moved on and reads the state's own members. Each room here is a
//! timeline whose members' events the run can read.

use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, UserId,
	events::room::{member::MembershipState, topic::RoomTopicEventContent},
	room_id, server_name, user_id,
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::{PduBuilder, RawPduId};

use super::{
	super::super::{
		key::{Audience, audience, federation, lane},
		runner::Outcome,
	},
	assert_keeps, queued, record_key, servers, step, step_parked,
};
use crate::{
	Services,
	rooms::short::ShortStateHash,
	test_utils::{
		bob, damage_state, fixture, member_event, membership, public_room, signed, state_pointer,
		timeline_event, timeline_room,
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

/// A server joining between a record's staging and its run does not receive the
/// event.
///
/// It was not in the room at the event, which can be hidden from it. Nor does a
/// server whose only member had left by the record's state receive the event.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_server_joining_after_its_record_does_not_receive_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, [_, (event, id)]) = remote_room(services, room).await?;

	// The first member of a.test in key order has left, and the next is joined.
	member(services, room, &cited, user_id!("@a0:a.test"), "leave").await?;
	member(services, room, &cited, user_id!("@d:d.test"), "leave").await?;
	schedule(services, room, &event, id).await?;

	let joins = member(services, room, &cited, user_id!("@c:c.test"), "join");
	let (outcome, joined) = step_parked(services, lane(&record_key(id)), joins).await;

	joined?;
	assert_handed(services, id, &outcome, "to the servers joined in the state it names").await
}

/// A server whose last member leaves between an event and its run receives the
/// event.
///
/// It was in the room at the event, and nothing else tells it what it missed.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_server_leaving_after_its_record_still_receives_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, _) = remote_room(services, room).await?;
	let topic = PduBuilder::state("", &RoomTopicEventContent::new("handed".into()));
	let id = built(services, room, topic).await?;
	let leaves = member(services, room, &cited, user_id!("@b:b.test"), "leave");
	let (outcome, left) = step_parked(services, lane(&record_key(id)), leaves).await;

	left?;
	assert_handed(services, id, &outcome, "to the server that left too").await
}

/// A kicked member's server receives the kick once the room has moved on.
///
/// The state the kick leaves no longer holds the member joined, so the server
/// comes from the record's audience alone.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_kicked_members_server_receives_the_kick() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, _) = remote_room(services, room).await?;
	let kick = membership(user_id!("@b:b.test"), MembershipState::Leave);
	let id = built(services, room, kick).await?;
	let joins = member(services, room, &cited, user_id!("@d:d.test"), "join");
	let (outcome, joined) = step_parked(services, lane(&record_key(id)), joins).await;

	joined?;
	assert_handed(services, id, &outcome, "to the target's server beside the room's").await
}

/// A room still in the state a record names gives its servers from the
/// membership index.
///
/// No member's event is read, so one that cannot be read holds nothing back.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_unmoved_room_reads_its_servers_from_the_index() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (_, [(_, unreadable), (event, id)]) = remote_room(services, room).await?;

	services.db["pduid_pdu"].remove(&unreadable);
	schedule(services, room, &event, id).await?;

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, "past a member's event it cannot read").await
}

/// A room that has moved on gives a record's servers from its state alone.
///
/// The membership index speaks for the room as it is now, so a fault in it does
/// not hold the record back.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_moved_rooms_record_needs_no_index() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, [_, (event, id)]) = remote_room(services, room).await?;

	schedule_then_join(services, room, &cited, &event, id).await?;

	let unreadable = [room.as_bytes(), &[0xFF], b"bad server"].concat();

	services.db["roomserverids"].insert(&unreadable, b"");

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, "past an index it cannot read").await
}

/// A server found joined has no more of its members' events read.
///
/// So another of its members' events that cannot be read does not hold the
/// record back.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_server_found_joined_is_read_no_further() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, [_, (event, id)]) = remote_room(services, room).await?;
	let later = user_id!("@later:a.test");
	let (_, unreadable) = member(services, room, &cited, later, "join").await?;

	services.db["pduid_pdu"].remove(&unreadable);
	schedule_then_join(services, room, &cited, &event, id).await?;

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, "past a later member of a server found").await
}

/// A member's event that cannot be read parks the record whole.
///
/// The event is queued for no server rather than for some only, and the parked
/// record names its state still, for the retry.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_failed_member_read_parks_the_record() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, [(_, unreadable), (event, id)]) = remote_room(services, room).await?;
	let version = state_pointer(services, room);

	services.db["pduid_pdu"].remove(&unreadable);
	schedule_then_join(services, room, &cited, &event, id).await?;

	let outcome = step(services, id).await;

	assert_parked(services, id, &outcome, version).await
}

/// A room's pointer that cannot be read parks the record whole.
///
/// Taken for a missing pointer, it would have the run read the membership index
/// of a room that has moved on.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_failed_pointer_read_parks_the_record() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (cited, [_, (event, id)]) = remote_room(services, room).await?;
	let version = state_pointer(services, room);

	schedule_then_join(services, room, &cited, &event, id).await?;
	services.db["roomid_shortstatehash"].insert(room, b"bad");

	let outcome = step(services, id).await;

	assert_parked(services, id, &outcome, version).await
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

/// A record naming another room's state parks, and that room's servers receive
/// nothing.
///
/// No producer stages one. A run that trusted it would hand the event to the
/// members of a room it is not in.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_record_naming_another_rooms_state_parks() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let other = room_id!("!other:localhost");
	let (_, [_, (_, id)]) = remote_room(services, room).await?;

	remote_room(services, other).await?;

	let version = state_pointer(services, other);
	let value = federation(Audience::Room, version);

	services.db["roomeffectpdu_obligation"].insert(&record_key(id), value);

	let outcome = step(services, id).await;

	assert_parked(services, id, &outcome, version).await
}

/// A record naming a state of a room without a pointer reads the room as it is.
///
/// Only a purge deletes the pointer, and it deletes the state's rows with it
/// unless their scan fails, so the state need not resolve.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn a_purged_rooms_record_reads_the_room_as_it_is() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!federation:localhost");
	let (_, [_, (event, id)]) = remote_room(services, room).await?;
	let version = state_pointer(services, room).expect("the room has state");

	schedule(services, room, &event, id).await?;
	services.db["roomid_shortstatehash"].remove(room);
	damage_state(services, version);

	let outcome = step(services, id).await;

	assert_handed(services, id, &outcome, "to the servers the membership index holds").await
}

/// Asserts that a record's step handed its event to a.test and b.test alone.
///
/// They are the remote servers of a `remote_room`; ours is never among the
/// queued. `whom` tells them in the words of the case.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_handed(
	services: &Services,
	id: RawPduId,
	outcome: &Outcome,
	whom: &str,
) -> Result {
	let expected = servers(&[server_name!("a.test"), server_name!("b.test")]);

	assert_eq!(*outcome, Outcome::Handled(record_key(id)), "the record runs");
	assert_eq!(queued(services, id).await?, expected, "its event goes {whom}");

	Ok(())
}

/// Asserts that a record's step parked it with its event queued for no server.
///
/// The parked record names `version` still, for its retry.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_parked(
	services: &Services,
	id: RawPduId,
	outcome: &Outcome,
	version: Option<ShortStateHash>,
) -> Result {
	let value = federation(Audience::Room, version);

	assert_eq!(*outcome, Outcome::Handled(record_key(id)), "the failed run ends");
	assert!(queued(services, id).await?.is_empty(), "queueing the event for no server");
	assert_keeps(services, id, &value).await;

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

/// Schedules an event, then joins `@c:c.test` to its room.
///
/// The record names the state before the join, so its run finds the room moved
/// on.
#[tracing::instrument(level = "debug", skip_all)]
async fn schedule_then_join(
	services: &Services,
	room: &RoomId,
	cited: &Cited,
	event: &EventId,
	id: RawPduId,
) -> Result {
	schedule(services, room, event, id).await?;
	member(services, room, cited, user_id!("@c:c.test"), "join").await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn schedule(services: &Services, room: &RoomId, event: &EventId, id: RawPduId) -> Result {
	services
		.obligations
		.schedule_federation(room, event, &id)
		.await
}

/// Builds and appends an event of `@bob:localhost`'s, returning its position.
///
/// Its federation record is outstanding there, as no worker runs.
#[tracing::instrument(level = "debug", skip_all)]
async fn built(services: &Services, room: &RoomId, builder: PduBuilder) -> Result<RawPduId> {
	let state_lock = services.state.mutex.lock(room).await;
	let event_id = services
		.timeline
		.build_and_append_pdu(builder, bob(), room, &state_lock)
		.await?;

	services.timeline.get_pdu_id(&event_id).await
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
