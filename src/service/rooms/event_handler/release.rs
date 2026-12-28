//! MSC1659: a redaction withheld until its event arrived, weighed again.
//!
//! The arrival of an event queues every redaction that was pending for it. The
//! worker takes one at a time through the incoming-event pipeline, which now
//! finds the event and appends the redaction if its sender may redact it. A
//! redaction already in the timeline is passed over.
//!
//! A queue rather than a call from the event's append, since the redaction of a
//! waiting redaction would nest one pipeline in another as deep as a peer
//! chooses, and since the event is placed under locks the pipeline takes.

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId, OwnedServerName,
	RoomId, RoomVersionId, UserId,
};
use tuwunel_core::{Result, debug, debug_warn, implement, utils::result::NotFound, warn};
use tuwunel_matrix::pdu::into_outgoing_federation;

/// A redaction queued for the worker, after its room.
///
/// The ID is the redaction's own, not that of the event that arrived.
pub(super) type Release = (OwnedRoomId, OwnedEventId);

/// A stored event in the form its origin delivered, and the server to name as
/// that origin.
///
/// No record says which server delivered it, so its sender's server stands in.
type Withheld = (CanonicalJsonObject, OwnedServerName);

/// Queues a redaction whose event arrived for the worker.
///
/// Nothing is weighed inline, since the caller holds the room's locks. One lost
/// to a shutdown, or whose weighing fails, stays soft-failed until it is offered
/// again; its event is already redacted.
#[implement(super::Service)]
pub(crate) fn release(&self, room_id: &RoomId, event_id: &EventId) {
	let (sender, _) = &self.releases;

	// Closed only at shutdown.
	sender
		.send((room_id.to_owned(), event_id.to_owned()))
		.ok();
}

/// Weighs queued redactions again, one at a time, until the queue closes.
///
/// Shutdown closes it. A redaction still queued then stays soft-failed.
#[implement(super::Service)]
#[tracing::instrument(name = "release", level = "debug", skip_all)]
pub(super) async fn release_worker(&self) {
	let (_, receiver) = &self.releases;

	while let Ok((room_id, event_id)) = receiver.recv_async().await {
		self.release_withheld(&room_id, &event_id).await;
	}
}

/// Weighs the queued redactions again, and those their arrivals queue in turn.
///
/// A test runs no workers, so queued redactions wait until released here.
#[cfg(test)]
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn release_queued(&self) {
	let (_, receiver) = &self.releases;

	while let Ok((room_id, event_id)) = receiver.try_recv() {
		self.release_withheld(&room_id, &event_id).await;
	}
}

/// Drops the queued redactions, as a shutdown would.
///
/// Returns how many there were.
#[cfg(test)]
#[implement(super::Service)]
pub(crate) fn lose_queued(&self) -> usize {
	let (_, receiver) = &self.releases;

	receiver.drain().count()
}

#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room_id,
		%event_id,
	),
)]
async fn release_withheld(&self, room_id: &RoomId, event_id: &EventId) {
	match self.weigh_again(room_id, event_id).await {
		| Ok(released) => debug!(released, "Weighed a withheld redaction again"),
		| Err(error) if error.is_transient_io() => warn!(%error, "Unreadable withheld redaction"),
		| Err(error) => debug_warn!(%error, "Failed to weigh a withheld redaction"),
	}
}

/// Runs a withheld redaction through the pipeline, bypassing only the backoff
/// that paces its redelivery.
///
/// Returns whether it is in the timeline afterwards. One no longer held outside
/// the timeline was accepted before, and is left as it is.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn weigh_again(&self, room_id: &RoomId, event_id: &EventId) -> Result<bool> {
	let room_version = self
		.services
		.state
		.get_room_version(room_id)
		.await?;

	let _federation = self.mutex_federation.lock(room_id).await;

	let Some((pdu, origin)) = self.withheld_pdu(event_id, &room_version).await? else {
		return Ok(true);
	};

	self.clear_delivery_backoff(event_id).await;
	self.handle_incoming_pdu(&origin, room_id, event_id, pdu, true)
		.await
		.map(|handled| handled.is_some())
}

/// An event held outside the timeline in the form its origin delivered, which
/// alone its signatures cover, with its sender's server as the origin.
///
/// `None` when no copy is held there or its sender is not valid.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn withheld_pdu(
	&self,
	event_id: &EventId,
	room_version: &RoomVersionId,
) -> Result<Option<Withheld>> {
	let pdu = self
		.services
		.timeline
		.get_outlier_pdu_json(event_id)
		.await
		.optional()?
		.and_then(|pdu| with_origin(into_outgoing_federation(pdu, room_version)));

	Ok(pdu)
}

/// Pairs a stored event with its sender's server, which the pipeline takes as
/// the origin.
///
/// A stored event keeps no record of the transaction that brought it, so its
/// sender's server stands in; an event without a valid sender pairs with none.
fn with_origin(pdu: CanonicalJsonObject) -> Option<Withheld> {
	let origin = pdu
		.get("sender")
		.and_then(CanonicalJsonValue::as_str)
		.and_then(|sender| <&UserId>::try_from(sender).ok())
		.map(|sender| sender.server_name().to_owned())?;

	Some((pdu, origin))
}
