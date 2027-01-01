//! These helpers build a public room's events, lay down a room followed over
//! federation and push another server's event into it.
//!
//! A test lays down a v11 room's timeline as this server would hold it, then
//! hands the next event to the receive path as a remote push.

use std::{iter::once, time::Duration};

use ruma::{
	OwnedEventId, OwnedRoomId, RoomId, RoomVersionId, ServerName, UserId, events::StateEventType,
	signatures::Ed25519KeyPair,
};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, boxed, config::Figment, utils::future::within};
use tuwunel_matrix::{
	PduEvent, RawPduId,
	room::state::resolution::StateMap,
	room_version::{RoomVersionRules, rules as room_version_rules},
};

use super::{
	StateEvent, alice, remote_key, remote_signed, room_created, save_room_state, signed,
	state_event, store_signed, with_field,
};
use crate::{Services, rooms::timeline::RoomMutexGuard};

/// The event's timeline row as the receive path reports it.
///
/// `None` when it placed none; on `Some`, whether this push placed the row rather
/// than finding it already placed.
type Handled = Option<(RawPduId, bool)>;

type Event = (OwnedEventId, JsonValue);

/// A version 12 room of another server, as a join over federation leaves it.
///
/// Its create event belongs to the room's state and is held outside the
/// timeline, whose oldest event is the creator's join.
pub(crate) struct Followed {
	/// The room's ID, which is the create event's ID under another sigil.
	pub(crate) room: OwnedRoomId,

	/// The create event as servers exchange it, naming no room.
	pub(crate) create: Event,

	/// The creator's join.
	pub(crate) join: OwnedEventId,

	/// The key the creator's server signs with.
	pub(crate) key: Ed25519KeyPair,
}

/// Appends a v11 room's events to its timeline in order, each with the state it
/// leaves, as for a room this server has followed from its creation.
///
/// The timeline lacks the empty state before the create event. Recording it
/// first lets an event whose only predecessor is the create resolve its state
/// here instead of fetching it.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
	),
)]
pub(crate) async fn timeline_room<Events>(
	services: &Services,
	room_id: &RoomId,
	events: Events,
) -> Result
where
	Events: IntoIterator<Item = (OwnedEventId, JsonValue)>,
	Events::IntoIter: Send,
{
	timeline_room_of(services, room_id, &RoomVersionId::V11, events).await
}

/// Appends a room's events as [`timeline_room`] does, under any room version.
///
/// The version sets how an event's ID and redacted form are made, so it is the
/// one the events were signed under.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
	),
)]
pub(crate) async fn timeline_room_of<Events>(
	services: &Services,
	room_id: &RoomId,
	version: &RoomVersionId,
	events: Events,
) -> Result
where
	Events: IntoIterator<Item = (OwnedEventId, JsonValue)>,
	Events::IntoIter: Send,
{
	let rules = room_version_rules(version)?;
	let _shortroomid = services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	save_room_state(services, room_id, &StateMap::new()).await?;

	let state_lock = services.state.mutex.lock(room_id).await;

	for event in events {
		append_event(services, room_id, &rules, event, &state_lock).await?;
	}

	Ok(())
}

/// Appends one more event to a v11 room's timeline, as [`timeline_room`]
/// appends each of its own.
///
/// It takes the room's state lock itself, so the caller must not hold it.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
	),
)]
pub(crate) async fn timeline_event(
	services: &Services,
	room_id: &RoomId,
	event: Event,
) -> Result<RawPduId> {
	let rules = room_version_rules(&RoomVersionId::V11)?;
	let state_lock = services.state.mutex.lock(room_id).await;

	append_event(services, room_id, &rules, event, &state_lock).await
}

// size firewall: an append sits inline in a release build
#[boxed]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
	),
)]
async fn append_event(
	services: &Services,
	room_id: &RoomId,
	rules: &RoomVersionRules,
	(event_id, event): Event,
	state_lock: &RoomMutexGuard,
) -> Result<RawPduId> {
	let (pdu, event) =
		PduEvent::from_object_federation(room_id, &event_id, from_value(event)?, rules)?;

	let state = services.state.prepare_local_state(&pdu).await?;

	services
		.timeline
		.append_local_pdu(&pdu, event, once(&*pdu.event_id), state, state_lock)
		.await
}

/// Lays down a version 12 room `creator` made on another server.
///
/// Only the creator's join is in the timeline. The create event is stored
/// separately, under the room's ID, as after a remote join.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn followed_room(services: &Services, creator: &UserId) -> Result<Followed> {
	let origin = creator.server_name();
	let key = remote_key(services, origin)?;
	let create = v12_create(&key, creator, 1)?;
	let room = OwnedRoomId::from_parts('!', create.0.localpart(), None)?;
	let join = json!({
		"type": "m.room.member",
		"state_key": creator,
		"content": { "membership": "join" },
		"room_id": room,
		"sender": creator,
		"origin_server_ts": 2,
		"depth": 2,
		"prev_events": [create.0],
		"auth_events": [],
	});

	let join = remote_signed(origin, &key, &RoomVersionId::V12, join)?;
	let join_id = join.0.clone();
	let held = with_field(create.1.clone(), "room_id", json!(room));
	let entry = store_signed(services, &StateEventType::RoomCreate, "", &create.0, held).await?;

	let _shortroomid = services
		.short
		.get_or_create_shortroomid(&room)
		.await?;

	save_room_state(services, &room, &[entry].into()).await?;

	let rules = room_version_rules(&RoomVersionId::V12)?;
	let state_lock = services.state.mutex.lock(&room).await;

	append_event(services, &room, &rules, join, &state_lock).await?;

	Ok(Followed { room, create, join: join_id, key })
}

/// Signs a version 12 create event of `creator`, sent at `ts`, with its
/// server's key.
///
/// Version 12 omits `room_id` from create events.
pub(crate) fn v12_create(key: &Ed25519KeyPair, creator: &UserId, ts: u64) -> Result<Event> {
	let event = json!({
		"type": "m.room.create",
		"state_key": "",
		"content": { "room_version": "12" },
		"sender": creator,
		"origin_server_ts": ts,
		"depth": 1,
		"prev_events": [],
		"auth_events": [],
	});

	remote_signed(creator.server_name(), key, &RoomVersionId::V12, event)
}

/// A configuration under which this server may contact loopback addresses.
///
/// It empties the denylist, so every other address is open to it too.
pub(crate) fn loopback() -> Figment {
	Figment::new().merge(("network.http.ip_range_denylist", Vec::<String>::new()))
}

/// Tells whether a request to `server` failed.
///
/// Tests name servers nothing listens at, so a recorded failure is the trace an
/// attempt to contact one leaves.
pub(crate) async fn asked(services: &Services, server: &str) -> Result<bool> {
	let server: &ServerName = server.try_into()?;

	let failed = services
		.federation
		.peer_has_failures(server)
		.await;

	Ok(failed)
}

/// Hands a timeline event to the federation receive path as another server's
/// push.
///
/// Past admission it can go on to fetch missing previous events from the
/// network, so the call is bounded.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
	),
)]
pub(crate) async fn receive(
	services: &Services,
	origin: &ServerName,
	room_id: &RoomId,
	(event_id, event): (OwnedEventId, JsonValue),
) -> Result<Handled> {
	let event = from_value(event)?;
	let is_timeline_event = true;
	let handled = services.event_handler.handle_incoming_pdu(
		origin,
		room_id,
		&event_id,
		event,
		is_timeline_event,
	);

	within(Duration::from_secs(10), handled, "the receive path did not stop at the checks")
		.await?
}

/// Builds a public v11 room's first three events.
///
/// They are its create event, the join of its creator `@bob:localhost` and its
/// join rules, in that order, each beside its event ID.
pub(crate) fn public_room(services: &Services, room_id: &RoomId) -> Result<[Event; 3]> {
	public_room_created(services, room_id, &json!({ "room_version": "11" }))
}

/// Builds a public room as [`public_room`] does, from the given create content.
///
/// `content` is the create event's entire content, `room_version` included.
pub(crate) fn public_room_created(
	services: &Services,
	room_id: &RoomId,
	content: &JsonValue,
) -> Result<[Event; 3]> {
	let [create, join] = room_created(services, room_id, content)?;
	let rules = public_join_rules(services, room_id, &create.0, &join.0)?;

	Ok([create, join, rules])
}

/// Builds a public room's join rules.
///
/// `create_id` and `join_id`, its creator's join, are its auth events.
fn public_join_rules(
	services: &Services,
	room_id: &RoomId,
	create_id: &OwnedEventId,
	join_id: &OwnedEventId,
) -> Result<Event> {
	state_event(services, room_id, StateEvent {
		kind: "m.room.join_rules",
		state_key: "",
		content: &json!({ "join_rule": "public" }),
		auth_events: &[create_id, join_id],
	})
}

/// Signs `@alice:localhost`'s v11 join of a public room.
///
/// `rules_id` is its previous event, and `create_id` and `rules_id` are its
/// auth events.
pub(crate) fn alice_join(
	services: &Services,
	room_id: &RoomId,
	create_id: &OwnedEventId,
	rules_id: &OwnedEventId,
) -> Result<Event> {
	let join = member_event(room_id, alice(), "join", create_id, rules_id);

	signed(services, &RoomVersionId::V11, join)
}

/// Builds `user_id`'s unsigned v11 member event of a public room.
///
/// `rules_id` is its previous event, and `create_id` and `rules_id` are its
/// auth events.
pub(crate) fn member_event(
	room_id: &RoomId,
	user_id: &UserId,
	membership: &str,
	create_id: &OwnedEventId,
	rules_id: &OwnedEventId,
) -> JsonValue {
	json!({
		"type": "m.room.member",
		"state_key": user_id,
		"content": { "membership": membership },
		"room_id": room_id,
		"sender": user_id,
		"origin_server_ts": 1,
		"depth": 3,
		"prev_events": [rules_id],
		"auth_events": [create_id, rules_id],
	})
}
