//! These helpers build a public room's events, lay down a room followed over
//! federation and push another server's event into it.
//!
//! A test lays down a v11 room's timeline as this server would hold it, then
//! hands the next event to the receive path as a remote push.

use std::{iter::once, sync::Arc, time::Duration};

use futures::FutureExt;
use ruma::{OwnedEventId, RoomId, RoomVersionId, ServerName, UserId};
use serde_json::{Value as JsonValue, from_value, json};
use tokio::time::timeout;
use tuwunel_core::{Result, err};
use tuwunel_matrix::{PduEvent, RawPduId, room_version::rules as room_version_rules};

use super::{StateEvent, alice, room_created, save_room_state, signed, state_event};
use crate::Services;

/// The event's timeline row as the receive path reports it.
///
/// `None` when it placed none; on `Some`, whether this push placed the row rather
/// than finding it already placed.
type Handled = Option<(RawPduId, bool)>;

type Event = (OwnedEventId, JsonValue);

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
	let rules = room_version_rules(&RoomVersionId::V11)?;
	let _shortroomid = services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	save_room_state(services, room_id, Arc::default()).await?;

	let state_lock = services.state.mutex.lock(room_id).await;
	let events = events.into_iter();

	// size firewall: the appends sit inline in a release build, so the room's
	// sequence is boxed once.
	async {
		for (event_id, event) in events {
			let event = from_value(event)?;
			let (pdu, event) =
				PduEvent::from_object_federation(room_id, &event_id, event, &rules)?;

			let state = services.state.prepare_local_state(&pdu).await?;

			services
				.timeline
				.append_local_pdu(&pdu, event, once(&*pdu.event_id), state, &state_lock)
				.await?;
		}

		Ok(())
	}
	.boxed()
	.await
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

	timeout(Duration::from_secs(10), handled)
		.await
		.map_err(|_| err!("the receive path did not stop at the checks"))?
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
