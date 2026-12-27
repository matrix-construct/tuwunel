use reqwest::StatusCode;
use serde_json::{Value, from_value, json};
use tuwunel_core::{
	Result, err,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, RoomId, UserId,
		events::{StateEventType, room::message::RoomMessageEventContent},
	},
};
use tuwunel_matrix::pdu::{PduBuilder, into_outgoing_federation};
use tuwunel_service::Services;

use super::{
	ALICE,
	client::{Client, field},
	latest::latest,
	refused::refused,
	room_state::state_id,
	sign::sign,
	signed_in, stored,
};

const EVENT_TYPE: &str = "org.example.state";

/// An event's content is an object, whoever made the event.
///
/// A room that holds another kind of content from before still takes new state in
/// its place.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn contents(services: &Services, base: &str) -> Result {
	let (alice_id, alice) = signed_in(services, base, ALICE).await?;
	let room = alice.create_room(&json!({})).await?;

	from_a_peer(services, &alice_id, &room).await?;
	in_a_new_room(&alice).await?;
	upgraded(services, &alice).await?;
	replaced(services, &alice, &room).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn from_a_peer(services: &Services, sender: &UserId, room: &RoomId) -> Result {
	let before = latest(services, room).await?;

	for content in not_objects() {
		let error = receive(services, sender, room, &content)
			.await
			.expect_err("an event whose content is no object was accepted");

		assert!(error.to_string().contains("`content`"), "{content}: {error}");
		assert_eq!(latest(services, room).await?, before, "{content} was stored");
	}

	let event_id = receive(services, sender, room, &json!({})).await?;

	assert_eq!(latest(services, room).await?, event_id, "an empty object was refused");

	Ok(())
}

/// Signs an event with this content and takes it in as a peer's.
///
/// The ingest does not ask which server signed it, so this one stands in for the
/// peer.
#[tracing::instrument(level = "debug", skip_all)]
async fn receive(
	services: &Services,
	sender: &UserId,
	room: &RoomId,
	content: &Value,
) -> Result<OwnedEventId> {
	let builder = PduBuilder::timeline(&RoomMessageEventContent::text_plain("replaced"));
	let (_, event) = sign(services, sender, room, builder).await?;
	let mut event = with_content(event, content)?;
	let version = services.state.get_room_version(room).await?;
	let event_id = services
		.server_keys
		.gen_id_hash_and_sign_event(&mut event, &version)?;

	let event = into_outgoing_federation(event, &version);

	let origin = services.globals.server_name();
	let is_timeline_event = true;

	services
		.event_handler
		.handle_incoming_pdu(origin, room, &event_id, event, is_timeline_event)
		.await?
		.ok_or_else(|| err!("{event_id} was not accepted"))?;

	Ok(event_id)
}

/// A room is not created at all when its initial state holds such content, or
/// content that cannot be signed.
///
/// The refusal must come before the room's first event, or a half-built room is
/// left behind.
#[tracing::instrument(level = "debug", skip_all)]
async fn in_a_new_room(alice: &Client<'_>) -> Result {
	let joined = alice.get("joined_rooms").await?;

	for content in not_objects()
		.into_iter()
		.chain([json!({ "at": 1.5 })])
	{
		let initial = json!({ "type": EVENT_TYPE, "state_key": "", "content": content });
		let response = alice
			.post_url(&alice.url("createRoom"), &json!({ "initial_state": [initial] }))
			.await?;

		refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;
		assert_eq!(alice.get("joined_rooms").await?, joined, "{content} left a room behind");
	}

	Ok(())
}

/// An upgrade leaves a malformed topic behind, but fails on malformed guest
/// access.
///
/// Both kinds are stored behind the server's back, since no route takes them.
#[tracing::instrument(level = "debug", skip_all)]
async fn upgraded(services: &Services, alice: &Client<'_>) -> Result {
	let room = alice
		.create_room(&json!({ "topic": "kept" }))
		.await?;

	let topic = state_id(services, &room, &StateEventType::RoomTopic, "").await?;
	let guests = state_id(services, &room, &StateEventType::RoomGuestAccess, "").await?;
	let guest_content = stored(services, &guests).await?["content"].take();
	let url = alice.url(&format!("rooms/{room}/upgrade"));
	let version = json!({ "new_version": "11" });

	store_content(services, &topic, &json!("text")).await?;
	store_content(services, &guests, &json!("text")).await?;

	let response = alice.post_url(&url, &version).await?;

	refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	store_content(services, &guests, &guest_content).await?;

	let upgraded = alice.post_json(&url, &version).await?;
	let replacement = field(&upgraded, "replacement_room")?;
	let topic = alice.url(&format!("rooms/{replacement}/state/m.room.topic/"));
	let response = alice.get_url(&topic).await?;

	refused(response, StatusCode::NOT_FOUND, "M_NOT_FOUND").await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn store_content(services: &Services, event_id: &EventId, content: &Value) -> Result {
	let pdu_id = services.timeline.get_pdu_id(event_id).await?;
	let event = services.timeline.get_pdu_json(event_id).await?;
	let event = with_content(event, content)?;

	services
		.timeline
		.replace_pdu(&pdu_id, &event)
		.await
}

/// The event that replaces such state names it, and leaves its content out.
///
/// The sender is the same throughout, so the check for a repeated state event
/// reads the old content too.
#[tracing::instrument(level = "debug", skip_all)]
async fn replaced(services: &Services, alice: &Client<'_>, room: &RoomId) -> Result {
	for content in not_objects() {
		let held = alice
			.put_state(room, EVENT_TYPE, "", &json!({ "before": content }))
			.await?;

		store_content(services, &held, &content).await?;

		let event_id = alice
			.put_state(room, EVENT_TYPE, "", &json!({ "after": content }))
			.await?;

		let event = stored(services, &event_id).await?;
		let unsigned = &event["unsigned"];

		assert_eq!(event["content"], json!({ "after": content }));
		assert_eq!(unsigned["replaces_state"], json!(held), "{event}");
		assert_eq!(unsigned["prev_sender"], event["sender"], "{event}");
		assert_eq!(unsigned.get("prev_content"), None, "{event}");
	}

	Ok(())
}

fn with_content(mut event: CanonicalJsonObject, content: &Value) -> Result<CanonicalJsonObject> {
	event.insert("content".into(), from_value(content.clone())?);

	Ok(event)
}

fn not_objects() -> [Value; 5] {
	[json!("text"), json!(5), json!(true), json!(null), json!([{}])]
}
