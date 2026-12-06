//! These helpers lay down a room followed over federation and push another
//! server's event into it.
//!
//! A test lays down a v11 room's timeline as this server would hold it, then
//! hands the next event to the receive path as a remote push.

use std::{iter::once, sync::Arc, time::Duration};

use futures::FutureExt;
use ruma::{OwnedEventId, RoomId, RoomVersionId, ServerName};
use serde_json::{Value as JsonValue, from_value};
use tokio::time::timeout;
use tuwunel_core::{Result, err};
use tuwunel_matrix::{PduEvent, RawPduId, room_version::rules as room_version_rules};

use super::save_room_state;
use crate::Services;

/// The event's timeline row as the receive path reports it.
///
/// `None` when it placed none; on `Some`, whether this push placed the row rather
/// than finding it already placed.
type Handled = Option<(RawPduId, bool)>;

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
		.await;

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
