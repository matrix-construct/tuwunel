#![cfg(test)]

use std::iter::once;

use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result, err,
	ruma::{EventId, OwnedEventId, RoomId, UserId, events::StateEventType},
};
use tuwunel_matrix::pdu::{PduCount, PduId, RawPduId};
use tuwunel_service::Services;

use self::{
	account::account,
	client::{Client, field, register},
	fixture::boot,
	query::query_path,
};

mod client;
mod fixture;

#[path = "client/account.rs"]
mod account;

#[path = "client/query.rs"]
mod query;

#[path = "client/event.rs"]
mod event;

#[path = "client/get.rs"]
mod get;

#[path = "client/membership.rs"]
mod membership;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "client/profile.rs"]
mod profile;

#[path = "client/put.rs"]
mod put;

#[path = "client/name.rs"]
mod name;

#[path = "client/state.rs"]
mod state;

#[path = "client/topic.rs"]
mod topic;

const ACCESS_TOKEN: &str = "sync-full-state-test-access-token";
const REMOVED_TOKEN: &str = "sync-full-state-test-removed-token";
const RENAMED_TOKEN: &str = "sync-full-state-test-renamed-token";
const DEPARTED_TOKEN: &str = "sync-full-state-test-departed-token";
const FRESH_TOKEN: &str = "sync-full-state-test-fresh-token";
const RETURNING_TOKEN: &str = "sync-full-state-test-returning-token";
const EMPTY_TIMELINE: &str = r#"{"room":{"timeline":{"limit":0}}}"#;

// Full-state responses carry quiet rooms even when the timeline is empty.
#[test]
fn full_state_includes_quiet_joined_rooms() -> Result { boot("sync-full-state", [], exercise) }

async fn exercise(services: &Services, base: &str) -> Result {
	let user = register(services, "fullstate", ACCESS_TOKEN).await?;
	let client = Client { services, base, token: ACCESS_TOKEN };
	let plain = client.create_private_room().await?;

	let encrypted = client.create_private_room().await?;

	let before = sync(&client, &[]).await?;
	let before = field(&before, "next_batch")?;

	// Make these the last events in their rooms: state-before-last-event
	// would lose the topic or encryption, with no timeline event to restore it.
	for (room, event_type, content) in [
		(&plain, "m.room.topic", json!({"topic": "quiet plain room"})),
		(&encrypted, "m.room.encryption", json!({"algorithm": "m.megolm.v1.aes-sha2"})),
	] {
		client
			.put_state(room, event_type, "", &content)
			.await?;
	}

	let initial = sync(&client, &[]).await?;
	let since = field(&initial, "next_batch")?;
	let incremental = sync(&client, &[("since", since)]).await?;

	for room in [&plain, &encrypted] {
		if incremental["rooms"]["join"]
			.get(room.as_str())
			.is_some()
		{
			return Err!("ordinary incremental sync included a quiet room");
		}
	}

	let unstable_query = [
		("since", since),
		("full_state", "true"),
		("org.matrix.msc4222.use_state_after", "true"),
	];

	for (case, query, state_field) in [
		(
			"quiet full state",
			[("since", since), ("full_state", "true")].as_slice(),
			"state",
		),
		("initial empty timeline", [("filter", EMPTY_TIMELINE)].as_slice(), "state"),
		(
			"initial full state with empty timeline",
			[("full_state", "true"), ("filter", EMPTY_TIMELINE)].as_slice(),
			"state",
		),
		(
			"incremental full state with empty timeline",
			[("since", since), ("full_state", "true"), ("filter", EMPTY_TIMELINE)].as_slice(),
			"state",
		),
		(
			"quiet stable state after",
			[("since", since), ("full_state", "true"), ("use_state_after", "true")].as_slice(),
			"state_after",
		),
		(
			"quiet unstable state after",
			unstable_query.as_slice(),
			"org.matrix.msc4222.state_after",
		),
	] {
		let response = sync(&client, query).await?;

		for (room, encrypted) in [(&plain, false), (&encrypted, true)] {
			check_room(&response, room, &user, encrypted, state_field)
				.map_err(|error| err!("{case}: {room}: {error}"))?;
		}
	}

	// A nonempty timeline keeps legacy state before its first event. The last
	// topic/encryption event belongs in this one-event timeline, not that state.
	let query = [("full_state", "true"), ("filter", r#"{"room":{"timeline":{"limit":1}}}"#)];

	let nonempty = sync(&client, &query).await?;
	let delta = sync(&client, &[("since", before), ("filter", EMPTY_TIMELINE)]).await?;

	for (room, event_type, content_key, expected) in [
		(&plain, "m.room.topic", "topic", "quiet plain room"),
		(&encrypted, "m.room.encryption", "algorithm", "m.megolm.v1.aes-sha2"),
	] {
		let joined = &delta["rooms"]["join"][room.as_str()];
		let state = joined["state"]["events"]
			.as_array()
			.ok_or_else(|| err!("empty incremental timeline omitted changed state"))?;

		if state_event(state, event_type, "")?["content"][content_key] != expected
			|| joined["timeline"]["events"]
				.as_array()
				.is_none_or(|events| !events.is_empty())
		{
			return Err!("empty incremental timeline lost its final state event");
		}

		let joined = &nonempty["rooms"]["join"][room.as_str()];
		let timeline = joined["timeline"]["events"]
			.as_array()
			.ok_or_else(|| err!("nonempty full-state response omitted the timeline"))?;

		if timeline.len() != 1
			|| state_event(timeline, event_type, "")?["content"][content_key] != expected
		{
			return Err!("nonempty full-state response lost its final state event");
		}

		let state = joined["state"]["events"]
			.as_array()
			.ok_or_else(|| err!("nonempty full-state response omitted legacy state"))?;

		state_event(state, "m.room.create", "")?;
		if state_event(state, "m.room.member", user.as_str())?["content"]["membership"] != "join"
		{
			return Err!(
				"nonempty full-state response lost the syncing user's joined membership"
			);
		}

		if state_event(state, event_type, "").is_ok() {
			return Err!("legacy state included the event at the start of its timeline");
		}
	}

	a_row_past_the_window_does_not_set_the_state(&client).await?;
	state_the_timeline_filter_hides_reaches_the_state_section(&client).await?;
	a_hidden_rename_replaces_the_member_event(&client).await?;
	a_replaced_departure_reaches_the_device_lists(&client).await?;
	a_shown_change_keeps_the_state_before_it(&client, &user).await?;
	a_fresh_join_the_timeline_hides_stays_in_state(&client).await?;
	a_removal_mid_sync_hides_later_state(&client).await
}

/// A room's state is current state, whatever a row past the window recorded.
///
/// A remote event stored while the sync gathers its rooms can carry a snapshot
/// from a branch that lacks the latest change. The planted row is such an event:
/// a copy of the name event, whose snapshot lacks the topic.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_row_past_the_window_does_not_set_the_state(client: &Client<'_>) -> Result {
	let services = client.services;
	let room = client.create_private_room().await?;
	let name = client
		.set_name(&room, "before the change")
		.await?;

	let before = sync(client, &[]).await?;
	let since = field(&before, "next_batch")?;
	let topic = client.set_topic(&room, "the change").await?;

	let copy = copy_past_the_window(services, &room, &name, 0).await?;
	let after = sync(client, &[("since", since), ("use_state_after", "true")]).await?;
	let quiet = field(&after, "next_batch")?;
	let query = [("since", quiet), ("full_state", "true"), ("filter", EMPTY_TIMELINE)];
	let legacy = sync(client, &query).await?;

	services.db.get("pduid_pdu")?.remove(&copy);
	for (response, section) in [(&after, "state_after"), (&legacy, "state")] {
		let events = section_events(response, &room, section)?;

		assert_eq!(
			state_event(events, "m.room.topic", "")?["event_id"],
			topic.as_str(),
			"{section}: {response}"
		);
	}

	Ok(())
}

/// Copies an event's timeline row to a count no sync's position reaches.
///
/// The copy is the `nth` row there. The event's ID still names the original.
async fn copy_past_the_window(
	services: &Services,
	room: &RoomId,
	event_id: &EventId,
	nth: u64,
) -> Result<RawPduId> {
	let shortroomid = services.short.get_shortroomid(room).await?;
	let count = PduCount::Normal(u64::from(u32::MAX).saturating_add(nth));
	let copy: RawPduId = PduId { shortroomid, count }.into();

	let pduid_pdu = services.db.get("pduid_pdu")?;
	let original = services.timeline.get_pdu_id(event_id).await?;
	let stored = pduid_pdu.get(&original).await?;

	pduid_pdu.insert(&copy, stored.as_ref());

	Ok(copy)
}

/// Legacy state carries the state events the timeline filter hides.
///
/// Only the latest event of a key is sent, and only when the state filter
/// accepts it. The name the timeline shows changing keeps its value from before
/// the window, which the timeline limit starts at the first topic.
#[tracing::instrument(level = "debug", skip_all)]
async fn state_the_timeline_filter_hides_reaches_the_state_section(
	client: &Client<'_>,
) -> Result {
	let room = client.create_private_room().await?;
	let before = sync(client, &[]).await?;
	let since = field(&before, "next_batch")?;

	let earlier = client.set_name(&room, "earlier").await?;

	client.set_topic(&room, "one").await?;
	let topic = client.set_topic(&room, "two").await?;
	let name = client.set_name(&room, "shown").await?;

	let latest = Some(topic.as_str());
	let hidden = r#"{"room":{"timeline":{"limit":3,"not_types":["m.room.topic"]}}}"#;
	let pattern = r#"{"room":{"timeline":{"limit":3,"not_types":["m.room.top*"]}}}"#;
	let unwanted = r#"{"room":{
		"timeline":{"limit":3,"not_types":["m.room.topic"]},
		"state":{"not_types":["m.room.topic"]}
	}}"#;

	for (case, query, expected) in [
		("incremental", [("since", since), ("filter", hidden)].as_slice(), latest),
		("pattern", [("since", since), ("filter", pattern)].as_slice(), latest),
		("initial", [("filter", hidden)].as_slice(), latest),
		("full state", [("full_state", "true"), ("filter", hidden)].as_slice(), latest),
		("unwanted", [("since", since), ("filter", unwanted)].as_slice(), None),
	] {
		let response = sync(client, query).await?;
		let state = section_events(&response, &room, "state")?;
		let timeline = section_events(&response, &room, "timeline")?;

		assert!(event_ids(state, "m.room.topic").eq(expected), "{case} state: {response}");
		assert_eq!(event_ids(timeline, "m.room.topic").count(), 0, "{case} timeline: {response}");
		assert_eq!(
			state_event(timeline, "m.room.name", "")?["event_id"],
			name.as_str(),
			"{case} name: {response}"
		);

		assert!(
			event_ids(state, "m.room.name").eq([earlier.as_str()]),
			"{case} earlier name: {response}"
		);
	}

	let everything = r#"{"room":{"timeline":{"limit":3,"not_types":["*"]}}}"#;
	let response = sync(client, &[("since", since), ("filter", everything)]).await?;
	let state = section_events(&response, &room, "state")?;

	assert!(section_events(&response, &room, "timeline")?.is_empty(), "{response}");

	for (event_type, latest) in [("m.room.topic", &topic), ("m.room.name", &name)] {
		assert!(event_ids(state, event_type).eq([latest.as_str()]), "{event_type}: {response}");
	}

	Ok(())
}

/// A member's hidden rename replaces the member event the start state holds.
///
/// Lazy loading reads that event for the sender the timeline shows, and a full
/// state reads it with the rest, so either could send the old name beside the
/// new one. As a membership event, it brings the member counts with it.
///
/// A topic set ahead of the window is in the state section beside it, whether or
/// not the client loads members lazily. A later kick reaches a lazy-loading client
/// though the user sent nothing in the window, and leaves the start state's event
/// in place when the state filter rejects it.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_hidden_rename_replaces_the_member_event(client: &Client<'_>) -> Result {
	let services = client.services;
	let (user_id, renamed) = account(services, client.base, "renamed", RENAMED_TOKEN).await?;
	let room = client.create_private_room().await?;

	client.admit(&room, &renamed, &user_id).await?;

	let join = member_event_id(services, &room, &user_id).await?;

	// The next round's state starts before the last event of this one.
	client
		.send_text(&room, "settled", "hello")
		.await?;

	let before = sync(client, &[]).await?;
	let since = field(&before, "next_batch")?;

	client
		.set_topic(&room, "ahead of the window")
		.await?;

	client.send_text(&room, "aside", "hello").await?;
	renamed.rename(&user_id, "after").await?;
	renamed
		.send_text(&room, "spoken", "hello")
		.await?;

	let full = r#"{"room":{"timeline":{"limit":2,"not_types":["m.room.member"]}}}"#;
	let lazy = r#"{"room":{
		"timeline":{"limit":2,"not_types":["m.room.member"]},
		"state":{"lazy_load_members":true}
	}}"#;

	for (case, query) in [
		("incremental", [("since", since), ("filter", full)].as_slice()),
		("incremental lazy", [("since", since), ("filter", lazy)].as_slice()),
		("initial", [("filter", full)].as_slice()),
		("initial lazy", [("filter", lazy)].as_slice()),
	] {
		let response = sync(client, query).await?;
		let names = member_events(&response, &room, &user_id)?
			.map(|event| &event["content"]["displayname"]);

		let topics = section_events(&response, &room, "state")?
			.iter()
			.filter(|event| event["type"] == "m.room.topic")
			.map(|event| (event["state_key"].as_str(), event["content"]["topic"].as_str()));

		assert!(names.eq(["after"]), "{case}: {response}");
		assert!(topics.eq([(Some(""), Some("ahead of the window"))]), "{case} topic: {response}");
		assert_eq!(
			response["rooms"]["join"][room.as_str()]["summary"]["m.joined_member_count"],
			2,
			"{case} count: {response}"
		);
	}

	client.act_on(&room, "kick", &user_id).await?;

	let kick = member_event_id(services, &room, &user_id).await?;
	let rejected = json!({ "room": {
		"timeline": { "limit": 3, "not_types": ["m.room.member"] },
		"state": { "senders": [user_id] },
	} });

	let unwitnessed = json!({ "room": {
		"timeline": { "limit": 1, "not_types": ["m.room.member"] },
		"state": { "lazy_load_members": true },
	} });

	for (filter, expected) in [(rejected, join), (unwitnessed, kick)] {
		let response = sync(client, &[("filter", &filter.to_string())]).await?;
		let events = member_events(&response, &room, &user_id)?.map(|event| &event["event_id"]);

		assert!(events.eq([expected.as_str()]), "{filter}: {response}");
	}

	Ok(())
}

/// A departure the hidden change replaces still reaches the device lists.
///
/// The kick falls in the gap before the one-event window and the filter hides
/// the new invite in it, so only the start state tells the server of the kick.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_replaced_departure_reaches_the_device_lists(client: &Client<'_>) -> Result {
	let services = client.services;
	let (user_id, departed) = account(services, client.base, "departed", DEPARTED_TOKEN).await?;

	let room = client.create_private_room().await?;

	client.admit(&room, &departed, &user_id).await?;

	let before = sync(client, &[]).await?;
	let since = field(&before, "next_batch")?;

	client.act_on(&room, "kick", &user_id).await?;
	client.act_on(&room, "invite", &user_id).await?;

	let invite = member_event_id(services, &room, &user_id).await?;
	let hidden = r#"{"room":{"timeline":{"limit":1,"not_types":["m.room.member"]}}}"#;
	let response = sync(client, &[("since", since), ("filter", hidden)]).await?;
	let events = member_events(&response, &room, &user_id)?.map(|event| &event["event_id"]);

	assert!(events.eq([invite.as_str()]), "state: {response}");
	assert_eq!(response["device_lists"]["left"], json!([user_id]), "left: {response}");

	Ok(())
}

/// A key whose latest change the timeline shows keeps its state from before the
/// window, though the timeline filter hides an earlier change to it.
///
/// The filter hides the kick and the new invite, which the room's creator sent,
/// and shows the return, which the returning user sent.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_shown_change_keeps_the_state_before_it(
	client: &Client<'_>,
	creator: &UserId,
) -> Result {
	let services = client.services;
	let (user_id, returning) =
		account(services, client.base, "returning", RETURNING_TOKEN).await?;

	let room = client.create_private_room().await?;

	client.admit(&room, &returning, &user_id).await?;

	let first_join = member_event_id(services, &room, &user_id).await?;

	client.act_on(&room, "kick", &user_id).await?;
	client.admit(&room, &returning, &user_id).await?;

	let filter = json!({ "room": { "timeline": { "limit": 3, "not_senders": [creator] } } });
	let filter: &str = &filter.to_string();

	for (case, query) in [
		("initial", [("filter", filter)].as_slice()),
		("full state", [("full_state", "true"), ("filter", filter)].as_slice()),
	] {
		let response = sync(client, query).await?;
		let events = member_events(&response, &room, &user_id)?.map(|event| &event["event_id"]);

		assert!(events.eq([first_join.as_str()]), "{case}: {response}");
		assert_eq!(
			section_events(&response, &room, "timeline")?.len(),
			1,
			"{case} timeline: {response}"
		);
	}

	Ok(())
}

/// The user's own join reaches them though the timeline has no place for it.
///
/// A fresh join without any other event moves from state to the timeline, whose
/// filter here hides it.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_fresh_join_the_timeline_hides_stays_in_state(client: &Client<'_>) -> Result {
	let services = client.services;
	let (user_id, fresh) = account(services, client.base, "fresh", FRESH_TOKEN).await?;
	let room = client.create_private_room().await?;
	let before = sync(&fresh, &[]).await?;
	let since = field(&before, "next_batch")?;

	client.admit(&room, &fresh, &user_id).await?;

	for types in ["*", "m.room.member"] {
		let filter = json!({ "room": { "timeline": { "limit": 0, "not_types": [types] } } });
		let query = [("since", since), ("filter", &filter.to_string())];
		let response = sync(&fresh, &query).await?;
		let joins = member_events(&response, &room, &user_id)?
			.map(|event| &event["content"]["membership"]);

		assert!(joins.eq(["join"]), "{types}: {response}");
		assert!(section_events(&response, &room, "timeline")?.is_empty(), "{response}");
	}

	Ok(())
}

/// A user removed while a sync gathers the room gets no state set afterwards.
///
/// The joined row put back after the kick stands for a room list read before
/// it. With the kick inside the window, no snapshot shows the user joined, so no
/// state is served. Moved past the sync's position, where a racing sync finds
/// it, the kick still records the state the user was owed.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_removal_mid_sync_hides_later_state(client: &Client<'_>) -> Result {
	let services = client.services;
	let (user_id, removed) = account(services, client.base, "removed", REMOVED_TOKEN).await?;
	let room = client.create_private_room().await?;

	client.admit(&room, &removed, &user_id).await?;

	let before = sync(&removed, &[]).await?;
	let since = field(&before, "next_batch")?;
	let name = client.set_name(&room, "while joined").await?;

	let userroomid_joined = services.db.get("userroomid_joined")?;
	let joined = userroomid_joined.qry(&(&user_id, &room)).await?;

	client.act_on(&room, "kick", &user_id).await?;

	let topic = client.set_topic(&room, "after the kick").await?;
	let kick = member_event_id(services, &room, &user_id).await?;

	userroomid_joined.put_raw((&user_id, &room), &joined);

	let hidden = r#"{"room":{"timeline":{"not_types":["m.room.name"]}}}"#;
	let after = [("since", since), ("use_state_after", "true")];
	let legacy = [("since", since), ("filter", hidden)];
	let cases = [("state_after", after), ("state", legacy)];

	for (section, query) in &cases {
		let response = sync(&removed, query).await?;
		let events = section_events(&response, &room, section)?;

		assert!(events.is_empty(), "{section} with the kick in the window: {response}");
	}

	move_past_the_window(services, &room, &kick, 0).await?;
	move_past_the_window(services, &room, &topic, 1).await?;

	for (section, query) in &cases {
		let response = sync(&removed, query).await?;
		let events = section_events(&response, &room, section)?;

		assert_eq!(
			event_ids(events, "m.room.topic").count(),
			0,
			"{section} after the kick: {response}"
		);
		assert_eq!(
			state_event(events, "m.room.name", "")?["event_id"],
			name.as_str(),
			"{section} before the kick: {response}"
		);
	}

	Ok(())
}

/// Moves an event's timeline row to a count no sync's position reaches.
///
/// The event's ID points to the new row, so the event stays readable.
async fn move_past_the_window(
	services: &Services,
	room: &RoomId,
	event_id: &EventId,
	nth: u64,
) -> Result {
	let original = services.timeline.get_pdu_id(event_id).await?;
	let copy = copy_past_the_window(services, room, event_id, nth).await?;

	services
		.db
		.get("eventid_pduid")?
		.insert(event_id.as_bytes(), copy);

	services.db.get("pduid_pdu")?.remove(&original);

	Ok(())
}

fn event_ids<'a>(events: &'a [Value], event_type: &str) -> impl Iterator<Item = &'a str> {
	events
		.iter()
		.filter(move |event| event["type"] == event_type)
		.filter_map(|event| event["event_id"].as_str())
}

/// The ID of a user's member event in a room's current state.
async fn member_event_id(
	services: &Services,
	room: &RoomId,
	user_id: &UserId,
) -> Result<OwnedEventId> {
	services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomMember, user_id.as_str())
		.await
}

/// A user's member events in the state section of a joined room.
fn member_events<'a>(
	response: &'a Value,
	room: &RoomId,
	user_id: &UserId,
) -> Result<impl Iterator<Item = &'a Value>> {
	let events = section_events(response, room, "state")?
		.iter()
		.filter(move |event| event["state_key"] == user_id.as_str());

	Ok(events)
}

/// One section's events of a joined room.
///
/// A section the response leaves out has none.
fn section_events<'a>(response: &'a Value, room: &RoomId, section: &str) -> Result<&'a [Value]> {
	let joined = response["rooms"]["join"]
		.get(room.as_str())
		.ok_or_else(|| err!("room missing from the response"))?;

	let events: &[Value] = joined[section]["events"]
		.as_array()
		.map_or(&[], Vec::as_slice);

	Ok(events)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn sync(client: &Client<'_>, query: &[(&str, &str)]) -> Result<Value> {
	let pairs: Vec<_> = once(("timeout", "0"))
		.chain(query.iter().copied())
		.collect();

	client.get(&query_path("sync", &pairs)?).await
}

fn check_room(
	response: &Value,
	room: &RoomId,
	user: &UserId,
	encrypted: bool,
	state_field: &str,
) -> Result {
	let joined = &response["rooms"]["join"][room.as_str()];
	let state = joined[state_field]["events"]
		.as_array()
		.ok_or_else(|| err!("quiet room omitted requested state"))?;

	if joined["timeline"]["events"]
		.as_array()
		.is_some_and(|events| !events.is_empty())
	{
		return Err!("quiet room unexpectedly has timeline events");
	}

	if state_field != "state" && joined.get("state").is_some() {
		return Err!("state-after response also included legacy state");
	}

	state_event(state, "m.room.create", "")?;
	let member = state_event(state, "m.room.member", user.as_str())?;

	if member["content"]["membership"] != "join" {
		return Err!("full state lost the syncing user's joined membership");
	}

	if encrypted {
		let encryption = state_event(state, "m.room.encryption", "")?;

		if encryption["content"]["algorithm"] != "m.megolm.v1.aes-sha2"
			|| encryption["unsigned"]["membership"] != "join"
		{
			return Err!("full state lost encryption content or membership annotation");
		}
	} else {
		if state
			.iter()
			.any(|event| event["type"] == "m.room.encryption")
		{
			return Err!("plain room unexpectedly has encryption state");
		}

		if state_event(state, "m.room.topic", "")?["content"]["topic"] != "quiet plain room" {
			return Err!("full state lost the latest topic");
		}
	}

	Ok(())
}

fn state_event<'a>(state: &'a [Value], event_type: &str, key: &str) -> Result<&'a Value> {
	state
		.iter()
		.find(|event| event["type"] == event_type && event["state_key"] == key)
		.ok_or_else(|| err!("full state omitted {event_type} with key {key}"))
}
