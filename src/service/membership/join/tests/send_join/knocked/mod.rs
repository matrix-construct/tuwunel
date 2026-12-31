use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};
use ruma::{OwnedEventId, RoomId, RoomVersionId, events::StateEventType, room_id};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, config::Figment, utils::IterStream};
use tuwunel_database::Database;
use tuwunel_matrix::event::gen_event_id;

use super::{complete_join, ingest_response};
use crate::{
	Services,
	migrations::{
		FIX_PDU_MISSING_ROOM_ID, legacy_fresh,
		manifold::legacy::encode::{
			Entries, advance, event, event_row, pointer, shortroomid, snapshot, state_key,
		},
		markers::remove as remove_marker,
		migrations,
	},
	rooms::short::ShortEventId,
	test_utils::{
		alice, alice_join, fixture, member_event, phased_fixture, public_room, save_room_state,
		signed, store_outlier, with_field,
	},
};

// Above every id the legacy rows name.
const SEEDED_BELOW: u64 = 1_000;

/// A join replaces the state an old remote knock left here, though that state
/// names a wrong create event or none.
///
/// Before release 2.0.0 a knock stored the stripped events of its answer as the
/// room's state, each under an ID hashed from the stripped form. The stripped
/// create event, where there is one, claims another room version, which is read
/// before the join.
#[tokio::test]
async fn a_join_replaces_the_state_an_old_knock_left() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	for (room_id, first) in rooms() {
		let room = public_room(services, room_id)?;
		let [(create_id, create), _, (_, rules)] = &room;
		let claimed = with_field(create.clone(), "content", json!({ "room_version": "10" }));
		let answer = [&claimed, rules]
			.into_iter()
			.skip_while(|event| event["type"] != first);

		knock_state(services, room_id, answer).await?;

		let version = services.state.get_room_version(room_id).await;

		assert_ne!(current_create(services, room_id).await, Some(create_id.clone()));
		assert_ne!(version.ok(), Some(RoomVersionId::V11), "{room_id}: the version claimed");

		assert_join_replaces(services, room_id, room).await?;
	}

	Ok(())
}

// Each room with the type of the first event its knock's answer held.
fn rooms() -> [(&'static RoomId, &'static str); 2] {
	[
		(room_id!("!stripped:localhost"), "m.room.create"),
		(room_id!("!createless:localhost"), "m.room.join_rules"),
	]
}

async fn knock_state<'a, Events>(services: &Services, room_id: &RoomId, events: Events) -> Result
where
	Events: Iterator<Item = &'a Value> + Send,
{
	let state = events
		.stream()
		.then(async |event| {
			let kind: StateEventType = from_value(event["type"].clone())?;
			let (event_id, stored) = cut_down(event)?;
			let stored = with_field(stored, "room_id", json!(room_id));

			store_outlier(services, &kind, "", &event_id, stored).await
		})
		.try_collect()
		.await?;

	save_room_state(services, room_id, Arc::new(state)).await?;

	Ok(())
}

/// Cuts an event down to the stripped form a knock's answer gives it, beside the
/// ID the knock stored it under.
///
/// That ID is hashed from the form as it came, before anything is added to it.
fn cut_down(event: &Value) -> Result<(OwnedEventId, Value)> {
	let stripped = json!({
		"type": event["type"],
		"state_key": event["state_key"],
		"content": event["content"],
		"sender": event["sender"],
	});

	let event_id = gen_event_id(&from_value(stripped.clone())?, &RoomVersionId::V11)?;
	let stored = with_field(stripped, "event_id", json!(event_id));

	Ok((event_id, stored))
}

/// Joins alice to a room by a remote server's answer, over the state a knock
/// left there.
///
/// The create event and the room version must both be the answer's, since the
/// version could still be read from the event the knock stored.
async fn assert_join_replaces(
	services: &Services,
	room_id: &RoomId,
	[(create_id, create), (_, join), (rules_id, rules)]: [(OwnedEventId, Value); 3],
) -> Result {
	let state = ingest_response(services, room_id, &[], &[create, join, rules]).await?;

	assert_eq!(state.len(), 3, "{room_id}: the whole response is admitted");

	let alice = alice_join(services, room_id, &create_id, &rules_id)?;

	complete_join(services, room_id, &state, alice).await?;

	let version = services.state.get_room_version(room_id).await?;

	assert_eq!(current_create(services, room_id).await, Some(create_id), "{room_id}");
	assert_eq!(version, RoomVersionId::V11, "{room_id}: the version of the new create");

	Ok(())
}

async fn current_create(services: &Services, room_id: &RoomId) -> Option<OwnedEventId> {
	services
		.state_accessor
		.room_state_get_id(room_id, &StateEventType::RoomCreate, "")
		.await
		.ok()
}

/// A join replaces the state an old remote knock left, once the state migration
/// has carried it.
///
/// That knock stored the stripped events of its answer without their room, so
/// startup files a stripped create event under a room made up for it, and only
/// then migrates the state. The room keeps a state of its own all the same.
#[tokio::test]
async fn a_join_replaces_a_knock_state_the_migration_carried() -> Result {
	let config = |_| Figment::new().merge(("admin.room.create", false));
	let Some((phase, fixture)) = phased_fixture(2, config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let db = &services.db;

	if phase == 0 {
		legacy_fresh(services).await?;
		services.users.create(alice(), None, None).await?;
		seed_knocks(services)?;
		remove_marker(db, FIX_PDU_MISSING_ROOM_ID)?;

		return db.engine.sync();
	}

	migrations(services).await?;

	for (room_id, _) in rooms() {
		let pointer = services
			.state
			.get_room_shortstatehash(room_id)
			.await?;

		assert!(pointer > SEEDED_BELOW, "{room_id} points at its migrated state: {pointer}");

		assert_join_replaces(services, room_id, public_room(services, room_id)?).await?;
	}

	Ok(())
}

// Writes each room's rows in the order the knock did: the answer, its state, the knock, its state.
fn seed_knocks(services: &Services) -> Result {
	let db = &services.db;
	let alice = alice();

	state_key(db, 1, "m.room.create", "");
	state_key(db, 2, "m.room.join_rules", "");
	state_key(db, 3, "m.room.member", alice.as_str());

	let ids = [(1, 21, 30, 31), (2, 22, 40, 41)];

	for ((room_id, first), (short, knocked, before, after)) in rooms().into_iter().zip(ids) {
		let [(create_id, create), _, (rules_id, rules)] = public_room(services, room_id)?;
		let knock = member_event(room_id, alice, "knock", &create_id, &rules_id);
		let (knock_id, knock) = signed(services, &RoomVersionId::V11, knock)?;
		let knock = with_field(knock, "event_id", json!(knock_id));
		let answer: Entries = [(1, 11, create), (2, 12, rules)]
			.into_iter()
			.skip_while(|(.., answered)| answered["type"] != first)
			.map(|(short, stored, answered)| Ok((short, seed_stripped(db, stored, &answered)?)))
			.collect::<Result<_>>()?;

		let state: Entries = answer
			.iter()
			.copied()
			.chain([(3, knocked)])
			.collect();

		shortroomid(db, room_id, short);
		snapshot(db, before, None, &answer);
		event(db, knocked, &knock_id, &knock, None);
		event_row(db, knocked, before);
		snapshot(db, after, Some((before, &answer)), &state);
		pointer(db, room_id, after);
	}

	advance(services, SEEDED_BELOW);

	Ok(())
}

fn seed_stripped(
	db: &Database,
	shorteventid: ShortEventId,
	answered: &Value,
) -> Result<ShortEventId> {
	let (event_id, stored) = cut_down(answered)?;

	event(db, shorteventid, &event_id, &stored, None);

	Ok(shorteventid)
}
