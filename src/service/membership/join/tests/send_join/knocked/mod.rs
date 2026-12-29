use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};
use ruma::{OwnedEventId, RoomId, RoomVersionId, events::StateEventType, room_id};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, config::Figment, utils::IterStream};
use tuwunel_matrix::event::gen_event_id;

use super::{complete_join, ingest_response};
use crate::{
	Services,
	test_utils::{alice_join, fixture, public_room, save_room_state, store_outlier, with_field},
};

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
	let rooms = [
		(room_id!("!stripped:localhost"), "m.room.create"),
		(room_id!("!createless:localhost"), "m.room.join_rules"),
	];

	for (room_id, first) in rooms {
		let [(create_id, create), (_, join), (rules_id, rules)] = public_room(services, room_id)?;
		let claimed = with_field(create.clone(), "content", json!({ "room_version": "10" }));
		let answer = [&claimed, &rules]
			.into_iter()
			.skip_while(|event| event["type"] != first);

		knock_state(services, room_id, answer).await?;

		let version = services.state.get_room_version(room_id).await;

		assert_ne!(current_create(services, room_id).await, Some(create_id.clone()));
		assert_ne!(version.ok(), Some(RoomVersionId::V11), "{room_id}: the version claimed");

		let state = ingest_response(services, room_id, &[], &[create, join, rules]).await?;

		assert_eq!(state.len(), 3, "{room_id}: the whole response is admitted");

		let alice = alice_join(services, room_id, &create_id, &rules_id)?;

		complete_join(services, room_id, &state, alice).await?;

		let version = services.state.get_room_version(room_id).await?;

		assert_eq!(current_create(services, room_id).await, Some(create_id), "{room_id}");
		assert_eq!(version, RoomVersionId::V11, "{room_id}: the version of the new create");
	}

	Ok(())
}

async fn knock_state<'a, Events>(services: &Services, room_id: &RoomId, events: Events) -> Result
where
	Events: Iterator<Item = &'a Value> + Send,
{
	let state = events
		.stream()
		.then(async |event| {
			let event_type = &event["type"];
			let kind: StateEventType = from_value(event_type.clone())?;
			let stripped = json!({
				"type": event_type,
				"state_key": event["state_key"],
				"content": event["content"],
				"sender": event["sender"],
			});

			let event_id = gen_event_id(&from_value(stripped.clone())?, &RoomVersionId::V11)?;
			let stored = with_field(stripped, "event_id", json!(event_id));
			let stored = with_field(stored, "room_id", json!(room_id));

			store_outlier(services, &kind, "", &event_id, stored).await
		})
		.try_collect()
		.await?;

	save_room_state(services, room_id, Arc::new(state)).await?;

	Ok(())
}

async fn current_create(services: &Services, room_id: &RoomId) -> Option<OwnedEventId> {
	services
		.state_accessor
		.room_state_get_id(room_id, &StateEventType::RoomCreate, "")
		.await
		.ok()
}
