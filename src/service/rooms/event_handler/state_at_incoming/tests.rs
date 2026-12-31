//! Tests the state after a prev event as the federation handler derives it.
//!
//! Fixtures store events as outliers and write snapshots directly, so setup
//! never calls the derivation under test.

use std::sync::Arc;

use futures::TryStreamExt;
use ruma::{EventId, RoomId, RoomVersionId, event_id, events::StateEventType, room_id, user_id};
use serde_json::{from_value, json};
use tuwunel_core::{
	Error, Result,
	config::Figment,
	err,
	utils::{IterStream, result::NotFound},
};
use tuwunel_matrix::{EventTypeExt, PduEvent};

use super::ForkError;
use crate::{
	Services,
	rooms::{short::ShortStateHash, state_compressor::CompressedState},
	test_utils::{compress_state, fixture, pdu_json, unmap_key, with_field, with_state_key},
};

/// Describes a seeded state event by its ID, type, state key and auth events.
type Seed<'a> = (&'a EventId, &'a str, &'a str, &'a [&'a EventId]);

const SENDER: &str = "@bob:localhost";

#[tokio::test]
async fn a_fork_chain_starts_from_the_holder_its_prev_replaces() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!fork:localhost");
	let (create, join) = (event_id!("$create"), event_id!("$join"));
	let (ancestor, old, new) = (event_id!("$ancestor"), event_id!("$old"), event_id!("$new"));

	// Only the name the prev replaces cites `ancestor`.
	let base =
		seed_room(services, room_id, &[(old, "m.room.name", "", &[create, join, ancestor])])
			.await?;

	outlier(services, room_id, (ancestor, "m.room.topic", "", &[create, join]))?;
	outlier(services, room_id, (new, "m.room.name", "", &[create, join]))?;

	let sstatehash = associate(services, room_id, new, base).await?;
	let prev = services.timeline.get_pdu(new).await?;
	let (state, chain) = services
		.event_handler
		.state_at_incoming_fork(room_id, &RoomVersionId::V11, sstatehash, prev)
		.await
		.map_err(into_error)?;

	let name = state.get(&(StateEventType::RoomName, "".into()));

	assert_eq!(name.map(AsRef::as_ref), Some(new), "the fork's state lost its prev");
	assert!(
		chain
			.into_iter()
			.any(|event_id| event_id == ancestor),
		"the fork's chain lost the ancestor only the replaced name reaches",
	);

	Ok(())
}

/// A fork whose state cannot be read is told apart from one whose chain cannot.
///
/// A key that does not resolve fails the state read before the chain starts, so
/// the caller falls back; a failed chain is an error of the call.
#[tokio::test]
async fn a_fork_state_failure_is_kept_apart_from_its_chain_failure() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!fork:localhost");
	let (create, join, new) = (event_id!("$create"), event_id!("$join"), event_id!("$new"));
	let base = seed_room(services, room_id, &[]).await?;

	outlier(services, room_id, (new, "m.room.name", "", &[create, join]))?;

	let sstatehash = associate(services, room_id, new, base).await?;
	let fork = async |room_version: &RoomVersionId| -> Result<_> {
		let prev = services.timeline.get_pdu(new).await?;
		let outcome = services
			.event_handler
			.state_at_incoming_fork(room_id, room_version, sstatehash, prev)
			.await;

		let failure = outcome.err();

		Ok(failure)
	};

	let unknown = fork(&RoomVersionId::try_from("unknown")?).await?;

	assert!(
		matches!(unknown, Some(ForkError::Chain(_))),
		"a chain of an unknown room version is not the chain's failure"
	);

	unmap_key(services, &StateEventType::RoomMember, SENDER).await?;
	services.clear_cache().await;

	let unresolved = fork(&RoomVersionId::V11).await?;

	assert!(
		matches!(unresolved, Some(ForkError::State(_))),
		"a key that does not resolve is not the state's failure"
	);

	Ok(())
}

/// A fork whose chain reaches an ancestor with an unreadable short ID fails.
///
/// Skipping the ancestor would leave it out of the auth difference whenever no
/// other fork reaches it.
#[tokio::test]
async fn a_fork_chain_through_an_unreadable_short_id_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!fork:localhost");
	let (create, join) = (event_id!("$create"), event_id!("$join"));
	let (ancestor, old, new) = (event_id!("$ancestor"), event_id!("$old"), event_id!("$new"));
	let base =
		seed_room(services, room_id, &[(old, "m.room.name", "", &[create, join, ancestor])])
			.await?;

	outlier(services, room_id, (ancestor, "m.room.topic", "", &[create, join]))?;
	outlier(services, room_id, (new, "m.room.topic", "", &[create, join]))?;

	let sstatehash = associate(services, room_id, new, base).await?;

	services.db["eventid_shorteventid"].insert(ancestor, b"bad");

	let prev = services.timeline.get_pdu(new).await?;
	let outcome = services
		.event_handler
		.state_at_incoming_fork(room_id, &RoomVersionId::V11, sstatehash, prev)
		.await;

	assert!(matches!(outcome, Err(ForkError::Chain(_))), "the fork skipped the ancestor");

	Ok(())
}

/// A prev whose key cannot be interned fails its fork.
///
/// Read as a missing snapshot instead, the fork would send resolution to fetch
/// the state from elsewhere.
#[tokio::test]
async fn a_fork_prev_whose_key_cannot_be_read_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!fork:localhost");
	let (create, join, fresh) = (event_id!("$create"), event_id!("$join"), event_id!("$fresh"));
	let kind = StateEventType::from("org.example.fresh");
	let base = seed_room(services, room_id, &[]).await?;

	outlier(services, room_id, (fresh, "org.example.fresh", "fresh", &[create, join]))?;

	let sstatehash = associate(services, room_id, fresh, base).await?;

	services.db["statekey_shortstatekey"].put_raw((&kind, "fresh"), b"bad");

	let prev = services.timeline.get_pdu(fresh).await?;
	let outcome = services
		.event_handler
		.state_at_incoming_fork(room_id, &RoomVersionId::V11, sstatehash, prev)
		.await;

	assert!(matches!(outcome, Err(ForkError::Intern(_))), "the key's read error was lost");

	Ok(())
}

#[tokio::test]
async fn a_prev_whose_key_is_new_has_it_interned() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!degree:localhost");
	let (create, join, fresh) = (event_id!("$create"), event_id!("$join"), event_id!("$fresh"));
	let kind = &StateEventType::from("org.example.fresh");
	let base = seed_room(services, room_id, &[]).await?;

	// A soft-failed event keeps its state row without entering the room's state.
	outlier(services, room_id, (fresh, "org.example.fresh", "fresh", &[create, join]))?;
	associate(services, room_id, fresh, base).await?;

	let key = async || {
		services
			.short
			.get_shortstatekey(kind, "fresh")
			.await
	};

	assert!(key().await.is_not_found(), "the fixture interned the prev's key");

	let (state, _) = services
		.event_handler
		.state_at_incoming_degree_one(&incoming(room_id, fresh)?)
		.await?
		.ok_or_else(|| err!("degree one found no state"))?;

	let held = state.get(&kind.with_state_key("fresh"));

	assert_eq!(held.map(AsRef::as_ref), Some(fresh), "the prev is not the holder of its key");
	assert!(key().await.is_ok(), "the prev's key was not interned");

	Ok(())
}

#[tokio::test]
async fn a_prev_with_a_state_row_and_no_event_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!degree:localhost");
	let gone = event_id!("$gone");
	let base = seed_room(services, room_id, &[]).await?;

	associate(services, room_id, gone, base).await?;

	let outcome = services
		.event_handler
		.state_at_incoming_degree_one(&incoming(room_id, gone)?)
		.await;

	assert!(outcome.is_err(), "a prev without its event was resolved: {outcome:?}");

	Ok(())
}

#[tokio::test]
async fn a_foreign_prev_with_unreadable_state_is_an_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room_id, other) = (room_id!("!degree:localhost"), room_id!("!other:localhost"));
	let foreign = event_id!("$foreign");

	outlier(services, other, (foreign, "m.room.name", "", &[]))?;

	let shorteventid = services
		.short
		.get_or_create_shorteventid(foreign)
		.await?;

	services.db["shorteventid_shortstatehash"].aput::<8, 8, _, _>(shorteventid, u64::MAX);

	let outcome = services
		.event_handler
		.state_at_incoming_degree_one(&incoming(room_id, foreign)?)
		.await;

	assert!(outcome.is_err(), "a foreign prev was taken as a state miss: {outcome:?}");

	Ok(())
}

// The room's create event and its sender's join come first, then `seeds`.
async fn seed_room(
	services: &Services,
	room_id: &RoomId,
	seeds: &[Seed<'_>],
) -> Result<CompressedState> {
	let create = event_id!("$create");
	let room: [Seed<'_>; 2] = [
		(create, "m.room.create", "", &[]),
		(event_id!("$join"), "m.room.member", SENDER, &[create]),
	];

	room.iter()
		.chain(seeds)
		.try_stream()
		.and_then(async |&(event_id, kind, state_key, auth_events)| {
			outlier(services, room_id, (event_id, kind, state_key, auth_events))?;

			Ok(compress_state(services, &kind.into(), state_key, event_id).await)
		})
		.try_collect()
		.await
}

// Leaves the event's key uninterned.
fn outlier(
	services: &Services,
	room_id: &RoomId,
	(event_id, kind, state_key, auth_events): Seed<'_>,
) -> Result {
	let event = pdu_json(event_id, room_id, user_id!("@bob:localhost"), kind, &json!({}));
	let event = with_field(with_state_key(event, state_key), "auth_events", json!(auth_events));

	services
		.timeline
		.add_pdu_outlier(event_id, &from_value(event)?);

	Ok(())
}

// The state recorded is the state before `event_id`.
async fn associate(
	services: &Services,
	room_id: &RoomId,
	event_id: &EventId,
	state: CompressedState,
) -> Result<ShortStateHash> {
	services
		.state
		.set_event_state(event_id, room_id, Arc::new(state))
		.await
}

fn incoming(room_id: &RoomId, prev: &EventId) -> Result<PduEvent> {
	let event = pdu_json(
		event_id!("$incoming"),
		room_id,
		user_id!("@bob:localhost"),
		"m.room.message",
		&json!({}),
	);

	from_value(with_field(event, "prev_events", json!([prev]))).map_err(Into::into)
}

fn into_error(error: ForkError) -> Error {
	match error {
		| ForkError::State(error) | ForkError::Chain(error) | ForkError::Intern(error) => error,
	}
}
