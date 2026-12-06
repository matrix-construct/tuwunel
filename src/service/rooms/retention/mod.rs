//! Retains original event JSON when accepted timeline events are redacted.
//!
//! Originals are indexed by redaction time for periodic expiry. Saving and
//! scheduled cleanup are controlled independently so operators can retain
//! originals indefinitely when expiry is disabled.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use futures::{Stream, TryStreamExt};
use ruma::{CanonicalJsonObject, EventId};
use tuwunel_core::{
	Result, debug, debug_info, expected, implement,
	utils::{BoolExt as _, TryReadyExt, result::NotFound, time::now},
};
use tuwunel_database::{Deserialized, Json, Map, Txn};
use tuwunel_matrix::pdu::PduEvent;

use crate::rooms::timeline::RoomMutexGuard;
#[cfg(test)]
use crate::test_utils::Fault;

#[cfg(test)]
mod tests;

/// Stores and expires the unredacted originals of redacted events.
///
/// Each retained event has a primary row and a time-ordered expiry index row.
/// The background worker removes entries once their configured retention
/// interval has elapsed.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	eventid_originalpdu: Arc<Map>,
	timeredacted_eventid: Arc<Map>,

	/// Fails the probe for an event's saved original.
	#[cfg(test)]
	pub(crate) saved_original: Fault,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			eventid_originalpdu: args.db["eventid_originalpdu"].clone(),
			timeredacted_eventid: args.db["timeredacted_eventid"].clone(),
			#[cfg(test)]
			saved_original: Fault::default(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		loop {
			let retention_seconds = self
				.services
				.config
				.rooms
				.redaction
				.retention_seconds;

			if retention_seconds != 0 {
				debug_info!("Cleaning up retained events");

				let now = now().as_secs();
				let count = self
					.timeredacted_eventid
					.keys::<(u64, &EventId)>()
					.ready_try_take_while(|(time_redacted, _)| {
						let time_redacted = *time_redacted;
						Ok(expected!(time_redacted + retention_seconds) < now)
					})
					.ready_try_fold_default(|count: usize, (time_redacted, event_id)| {
						self.eventid_originalpdu.remove(event_id);
						self.timeredacted_eventid
							.del((time_redacted, event_id));
						Ok(count.saturating_add(1))
					})
					.await?;

				debug_info!(?count, "Finished cleaning up retained events");
			}

			let expired = self.services.sticky.sweep().await;

			debug!(?expired, "Swept expired sticky event index rows");

			tokio::select! {
				() = tokio::time::sleep(Duration::from_hours(1)) => {},
				() = self.services.server.until_shutdown() => return Ok(())
			};
		}
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Returns a retained original decoded as a PDU.
///
/// Missing rows and malformed stored JSON are reported to the caller.
#[implement(Service)]
pub async fn get_original_pdu(&self, event_id: &EventId) -> Result<PduEvent> {
	self.eventid_originalpdu
		.get(event_id)
		.await?
		.deserialized()
}

/// Returns a retained original as canonical event JSON.
///
/// Missing rows and malformed stored JSON are reported to the caller.
#[implement(Service)]
pub async fn get_original_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
	self.eventid_originalpdu
		.get(event_id)
		.await?
		.deserialized()
}

/// Retains an event's original JSON before it is redacted, in a write of its
/// own.
///
/// Saving is skipped when saving originals is disabled, an original already
/// exists, or reading for one fails. The primary row and its redaction-time
/// expiry index are committed in one transaction while the caller retains the
/// room timeline guard.
#[implement(Service)]
pub async fn save_original_pdu(
	&self,
	event_id: &EventId,
	pdu: &CanonicalJsonObject,
	_state_lock: &RoomMutexGuard,
) {
	if self.retains(event_id).await.unwrap_or(false) {
		self.commit_original(event_id, pdu);
	}
}

/// Returns true when saving originals is enabled and the event has no saved
/// original.
///
/// A failed read of a saved original is returned rather than read as none, so
/// a repeat redaction never replaces the original with the redacted row.
#[implement(Service)]
pub(crate) async fn retains(&self, event_id: &EventId) -> Result<bool> {
	if self
		.services
		.config
		.rooms
		.redaction
		.save_unredacted_events
		.is_false()
	{
		return Ok(false);
	}

	let saved = self.eventid_originalpdu.exists(event_id).await;

	#[cfg(test)]
	let saved = self.saved_original.read(saved);

	saved.present().map(|saved| saved.is_none())
}

#[implement(Service)]
fn commit_original(&self, event_id: &EventId, pdu: &CanonicalJsonObject) {
	let mut txn = self.services.db.txn();

	self.stage_original(&mut txn, event_id, pdu);
	txn.execute();
}

/// Stages a retained original and its expiry index in the redaction's write.
///
/// The expiry is keyed by the redaction time, which the cleanup worker reads.
#[implement(Service)]
pub(crate) fn stage_original(
	&self,
	txn: &mut Txn,
	event_id: &EventId,
	pdu: &CanonicalJsonObject,
) {
	txn.raw_put(&self.eventid_originalpdu, event_id, Json(pdu));
	txn.put_raw(&self.timeredacted_eventid, (now().as_secs(), event_id), []);
}

/// Streams the raw JSON values of all retained originals.
///
/// Values borrow the database cursor and must be owned before they are retained
/// across another poll. Storage errors remain in the stream.
#[implement(Service)]
pub fn retained_pdus_raw(&self) -> impl Stream<Item = Result<&[u8]>> + Send {
	self.eventid_originalpdu
		.raw_stream()
		.map_ok(|x| x.1)
}

/// Drops the retained original of a purged event.
///
/// The paired expiry-index row is deliberately left for the retention worker
/// to reap at its scheduled time.
#[implement(Service)]
pub fn purge_original(&self, event_id: &EventId) { self.eventid_originalpdu.remove(event_id); }
