//! A forced room state is resolved and installed under the room's state lock.
//!
//! Each test holds a lock that the force-set or a competing writer needs, and
//! checks that the room's state pointer stays put while that writer waits.

use std::{pin::pin, time::Duration};

use futures::future::join;
use ruma::{
	OwnedEventId, RoomId, RoomVersionId,
	events::{RoomAccountDataEventType, StateEventType, room::topic::RoomTopicEventContent},
	room_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::future::{pending_after, within},
};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::{EventTypeExt, pdu::PduBuilder, room::state::resolution::StateMap};

use crate::{
	Services,
	rooms::{short::ShortStateHash, timeline::RoomMutexGuard},
	test_utils::{
		StateEvent, alice, alice_join, bob, direct, fixture, full_state, public_room,
		public_room_created, put_predecessor_data, room, state_event, state_with, store_signed,
		timeline_room, unmap_event,
	},
};

/// How long a test holding a lock lets the writer that needs it run before
/// checking that the writer is still pending.
///
/// The probe polls the writer while the test still holds the lock.
const PARKED: Duration = Duration::from_millis(500);

/// Unlike [`PARKED`], bounds a writer expected to finish: one still running
/// after this long counts as hung, and the test fails rather than waiting on it.
const HUNG: Duration = Duration::from_secs(10);

/// A force-set takes the room's state lock before it reads the room's state.
///
/// The remote's state is the room's own, and the creator sets a topic under the
/// lock the test holds while the force-set waits. The installed state keeps the
/// topic; a force-set that resolved before taking the lock would reinstall the
/// state it read, without the topic.
#[tokio::test]
async fn the_force_set_waits_for_the_state_lock_before_it_resolves() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!forced:localhost");

	timeline_room(services, room_id, room(services, room_id)?).await?;

	let before = pointer(services, room_id).await?;
	let remote = full_state(services, before).await?;
	let state_lock = services.state.mutex.lock(room_id).await;
	let forced = force_set(services, room_id, remote);
	let mut forced = pin!(forced);

	assert!(pending_after(PARKED, forced.as_mut()).await, "the force-set waits for the lock");
	assert_eq!(pointer(services, room_id).await?, before, "the pointer kept while it waits");

	let topic = set_topic(services, room_id, &state_lock).await?;

	drop(state_lock);
	finished(forced).await??;

	assert_eq!(
		current_topic(services, room_id).await,
		Some(topic),
		"the topic set while the force-set waited is kept"
	);

	Ok(())
}

/// A local state change waits for a force-set holding the room's state lock
/// until the forced state commits.
///
/// The remote's state adds Alice's first join into a successor room. The
/// force-set holds the successor room's state lock while it waits for Alice's
/// account data lock, which the test holds. Once the test releases it, the
/// force-set copies her tags and `m.direct` entry from the predecessor room and
/// publishes her join, and the creator's topic follows that join.
#[tokio::test]
async fn a_local_state_change_waits_for_the_force_set_to_publish() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room_id, old) = (room_id!("!successor:localhost"), room_id!("!old:localhost"));
	let (joined, event) = public_successor(services, room_id, old).await?;
	let member = &StateEventType::RoomMember;
	let alice_key = alice().as_str();
	let alice_joins = store_signed(services, member, alice_key, &joined, event).await?;

	put_predecessor_data(services, old, alice()).await?;

	let before = pointer(services, room_id).await?;
	let remote = state_with(services, before, [alice_joins]).await?;
	let resolved = remote.clone();
	let alice_lock = services.account_data.lock(alice()).await;
	let forced = force_set(services, room_id, remote);
	let mut forced = pin!(forced);

	assert!(pending_after(PARKED, forced.as_mut()).await, "the force-set waits for Alice");

	// Before the contender first runs, so only the force-set can hold it.
	let held = services.state.mutex.try_lock(room_id).is_err();

	assert!(held, "the force-set holds the room's state lock");

	let contender = async {
		let state_lock = services.state.mutex.lock(room_id).await;

		set_topic(services, room_id, &state_lock).await
	};

	let mut contender = pin!(contender);
	let waits = pending_after(PARKED, contender.as_mut()).await;

	assert!(waits, "the topic waits for the force-set");
	assert_eq!(pointer(services, room_id).await?, before, "the pointer kept while both wait");
	assert_eq!(current_topic(services, room_id).await, None, "no topic while both wait");

	drop(alice_lock);

	// Poll both writers, so an early unlock can expose the old state beneath the
	// topic.
	let (forced, topic) = finished(join(forced, contender)).await?;

	forced?;

	let topic = topic?;
	let below_topic = services.state.pdu_shortstatehash(&topic).await?;
	let below = full_state(services, below_topic).await?;
	let current_join = services
		.state_accessor
		.room_state_get_id(room_id, member, alice_key)
		.await
		.ok();

	let alice_joined = services
		.state_cache
		.is_joined(alice(), room_id)
		.await;

	let tags: JsonValue = services
		.account_data
		.get_room(room_id, alice(), RoomAccountDataEventType::Tag)
		.await?;

	let listed = direct(services, alice()).await?;
	let joined_count = services
		.state_cache
		.room_joined_count(room_id)
		.await?;

	assert_eq!(below, resolved, "the topic follows the forced state");
	assert_eq!(current_join, Some(joined), "Alice's join is current");
	assert_eq!(current_topic(services, room_id).await, Some(topic), "the topic is current");
	assert!(alice_joined, "Alice joined");
	assert_eq!(tags["content"], json!({ "tags": { "u.work": {} } }), "her tags copied");
	assert_eq!(listed["@bob:localhost"], json!([old, room_id]), "her m.direct entry copied");
	assert_eq!(joined_count, 2, "Bob and Alice joined");

	Ok(())
}

/// A fork whose auth chain does not load refuses the resolution.
///
/// Only the incoming fork holds the topic, whose chain reaches an ancestor with
/// an unreadable short ID. The topic passes auth against the rest of the state,
/// so resolving over the chains that did load would accept it.
#[tokio::test]
async fn a_failed_fork_auth_chain_refuses_the_resolution() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!chained:localhost");
	let [create, join] = room(services, room_id)?;
	let name = StateEvent {
		kind: "m.room.name",
		state_key: "",
		content: &json!({ "name": "ancestor" }),
		auth_events: &[&create.0, &join.0],
	};

	let (ancestor, name) = state_event(services, room_id, name)?;
	let topic = StateEvent {
		kind: "m.room.topic",
		state_key: "",
		content: &json!({ "topic": "incoming" }),
		auth_events: &[&create.0, &join.0, &ancestor],
	};

	let (topic, event) = state_event(services, room_id, topic)?;

	timeline_room(services, room_id, [create, join]).await?;

	store_signed(services, &StateEventType::RoomName, "", &ancestor, name).await?;

	let topic = store_signed(services, &StateEventType::RoomTopic, "", &topic, event).await?;
	let current = pointer(services, room_id).await?;
	let incoming = state_with(services, current, [topic]).await?;

	services.db["eventid_shorteventid"].insert(&ancestor, b"bad");

	let resolved = services
		.event_handler
		.resolve_state(room_id, &RoomVersionId::V11, incoming)
		.await;

	let refused = resolved.as_ref().is_err_and(|error| {
		error
			.to_string()
			.contains("Fork auth chain failed to load")
	});

	assert!(refused, "a fork without its chain was resolved: {resolved:?}");

	Ok(())
}

/// A current state with a row that cannot be read refuses the resolution.
///
/// The row naming the state's version is damaged, and then the row of one cell.
/// Forcing a state resolved from the remaining rows would remove the unread cells
/// from the room.
#[tokio::test]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_damaged_current_state_refuses_the_resolution() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!damaged:localhost");
	let rows = &services.db["roomcell_shorteventid"];

	timeline_room(services, room_id, public_room(services, room_id)?).await?;

	let current = pointer(services, room_id).await?;
	let remote = full_state(services, current).await?;
	let damaged = [
		("version row", serialize_key((room_id, Interfix))?),
		("cell", serialize_key((room_id, "m.room.join_rules", ""))?),
	];

	for (name, key) in damaged {
		let stored = rows.get(&key).await?.to_vec();

		rows.insert(&key, [1_u8; 7]);

		let forced = force_set(services, room_id, remote.clone()).await;

		assert!(forced.is_err(), "a state with a damaged {name} was resolved");
		assert_eq!(
			pointer(services, room_id).await?,
			current,
			"the pointer moved over a damaged {name}"
		);

		rows.insert(&key, stored);
	}

	force_set(services, room_id, remote).await
}

/// A current entry whose event does not resolve is left out of its fork.
///
/// The incoming state still holds the lost topic, so the resolution takes it
/// from there.
#[tokio::test]
async fn leaves_out_a_current_event_that_does_not_resolve() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!partial:localhost");

	timeline_room(services, room_id, public_room(services, room_id)?).await?;

	let state_lock = services.state.mutex.lock(room_id).await;
	let topic = set_topic(services, room_id, &state_lock).await?;

	drop(state_lock);

	let current = pointer(services, room_id).await?;
	let incoming = full_state(services, current).await?;
	let held = incoming.get(&StateEventType::RoomTopic.with_state_key(""));

	assert_eq!(held, Some(&topic), "the room's state lacks its topic");

	unmap_event(services, &topic).await?;

	let resolved = services
		.event_handler
		.resolve_state(room_id, &RoomVersionId::V11, incoming.clone())
		.await;

	let as_incoming = resolved
		.as_ref()
		.is_ok_and(|state| state == &incoming);

	assert!(as_incoming, "the resolution is not the incoming state: {resolved:?}");

	Ok(())
}

/// Lays down a v11 room `@bob:localhost` created as the successor of
/// `predecessor`, open to anyone, and signs Alice's join into it.
///
/// The join is returned beside its event ID, not stored.
async fn public_successor(
	services: &Services,
	room_id: &RoomId,
	predecessor: &RoomId,
) -> Result<(OwnedEventId, JsonValue)> {
	let content = json!({
		"room_version": "11",
		"predecessor": { "room_id": predecessor, "event_id": "$tombstone" },
	});

	let [create, join, rules] = public_room_created(services, room_id, &content)?;
	let joined = alice_join(services, room_id, &create.0, &rules.0)?;

	timeline_room(services, room_id, [create, join, rules]).await?;

	Ok(joined)
}

/// Forces `room_id` onto its state resolved with `remote`, as the admin
/// force-set does.
///
/// Every room these tests build is a v11 room, so the version is fixed.
async fn force_set(
	services: &Services,
	room_id: &RoomId,
	remote: StateMap<OwnedEventId>,
) -> Result {
	services
		.event_handler
		.resolve_and_force_state(room_id, &RoomVersionId::V11, remote)
		.await
}

async fn finished<F: Future>(future: F) -> Result<F::Output> {
	within(HUNG, future, &format!("still running after {HUNG:?}")).await
}

/// Sets the room's topic as `@bob:localhost`, returning the event's ID.
///
/// The guard must belong to `room_id`.
async fn set_topic(
	services: &Services,
	room_id: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result<OwnedEventId> {
	let content = RoomTopicEventContent::new("set beside a force-set".to_owned());

	services
		.timeline
		.build_and_append_pdu(PduBuilder::state("", &content), bob(), room_id, state_lock)
		.await
}

async fn pointer(services: &Services, room_id: &RoomId) -> Result<ShortStateHash> {
	services
		.state
		.get_room_shortstatehash(room_id)
		.await
}

async fn current_topic(services: &Services, room_id: &RoomId) -> Option<OwnedEventId> {
	services
		.state_accessor
		.room_state_get_id(room_id, &StateEventType::RoomTopic, "")
		.await
		.ok()
}
