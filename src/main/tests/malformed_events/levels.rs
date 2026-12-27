use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{
		CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId, RoomId, events::StateEventType,
	},
};
use tuwunel_service::Services;

use super::{
	ALICE,
	client::{Client, field},
	refused::refused,
	signed_in, stored,
};

/// Rooms before version 10 may hold levels written as strings, which clients
/// write back whole when they change one level.
///
/// Each is stored as the integer it stands for, on every route that sets
/// levels. Text that is no integer is refused, as is any text from version 10 on.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn levels(services: &Services, base: &str) -> Result {
	let (user, alice) = signed_in(services, base, ALICE).await?;
	let strings = json!({
		"ban": "50",
		"events": { "m.room.name": " +60 ", "m.room.topic": 70 },
		"notifications": { "room": "40" },
		"users": { user.as_str(): "0100", "@bob:localhost": "-5" },
		"org.example.note": "7",
	});

	let integers = json!({
		"ban": 50,
		"events": { "m.room.name": 60, "m.room.topic": 70 },
		"notifications": { "room": 40 },
		"users": { user.as_str(): 100, "@bob:localhost": -5 },
		"org.example.note": "7",
	});

	let options = json!({ "room_version": "9", "power_level_content_override": strings });
	let room = alice.create_room(&options).await?;
	let created = current_content(services, &room).await?;

	assert_eq!(created["invite"], 25, "the server's own default: {created}");

	for (field, value) in integers.as_object().into_iter().flatten() {
		assert_eq!(created[field], *value, "createRoom's {field}: {created}");
	}

	let changed = alice
		.put_state(&room, "m.room.power_levels", "", &strings)
		.await?;

	assert_eq!(content_of(services, &changed).await?, integers, "a client's change");

	let unreadable = json!({ "ban": "fifty", "users": { user.as_str(): 100 } });

	refused_levels(&alice, &room, &unreadable).await?;

	store_levels(services, &changed, strings.clone()).await?;

	let replacement = upgraded(&alice, &room, "10").await?;
	let copied = current_content(services, &replacement).await?;

	assert_eq!(copied["events"], integers["events"], "the upgraded room: {copied}");
	assert_eq!(copied["ban"], 50, "the upgraded room: {copied}");

	let above =
		json!({ "events": { "m.room.tombstone": "200" }, "users": { user.as_str(): "200" } });

	let options = json!({ "room_version": "9" });
	let room = alice.create_room(&options).await?;
	let levels = current(services, &room).await?;

	store_levels(services, &levels, above).await?;

	let replacement = upgraded(&alice, &room, "12").await?;
	let copied = current_content(services, &replacement).await?;

	assert_eq!(copied["events"]["m.room.tombstone"], 200, "a level fell: {copied}");

	let own = json!({ "invite": 0 });
	let options = json!({ "room_version": "10", "power_level_content_override": own });
	let room = alice.create_room(&options).await?;
	let before = current(services, &room).await?;

	refused_levels(&alice, &room, &strings).await?;

	assert_eq!(current(services, &room).await?, before, "version 10 takes integers alone");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn current_content(services: &Services, room: &RoomId) -> Result<Value> {
	content_of(services, &current(services, room).await?).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn content_of(services: &Services, event_id: &OwnedEventId) -> Result<Value> {
	stored(services, event_id)
		.await
		.map(|mut event| event["content"].take())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn current(services: &Services, room: &RoomId) -> Result<OwnedEventId> {
	services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomPowerLevels, "")
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refused_levels(alice: &Client<'_>, room: &RoomId, levels: &Value) -> Result {
	let response = alice
		.put_state_response(room, "m.room.power_levels", "", levels)
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM")
		.await
		.map(drop)
}

/// Rewrites a stored event's content as an older server could have sent it.
///
/// The server itself no longer sends levels as strings.
#[tracing::instrument(level = "debug", skip_all)]
async fn store_levels(services: &Services, event_id: &EventId, levels: Value) -> Result {
	let position = services.timeline.get_pdu_id(event_id).await?;
	let event = services.timeline.get_pdu_json(event_id).await?;
	let content = CanonicalJsonValue::try_from(levels)?;
	let event = event
		.into_iter()
		.chain([("content".into(), content)])
		.collect();

	services
		.timeline
		.replace_pdu(&position, &event)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn upgraded(alice: &Client<'_>, room: &RoomId, version: &str) -> Result<OwnedRoomId> {
	let path = format!("rooms/{room}/upgrade");
	let reply = alice
		.post(&path, &json!({ "new_version": version }))
		.await?;

	Ok(RoomId::parse(field(&reply, "replacement_room")?)?)
}
