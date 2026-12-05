//! Selectively removes historical accepted events from a room timeline.
//!
//! Purging preserves state events and leaves forward-extremity mappings
//! untouched while coordinating deletion from search, relation, and
//! redaction-retention indexes. Selection follows room stream order rather
//! than graph depth.

use futures::TryStreamExt;
use ruma::{EventId, RoomId, api::Direction};
use tuwunel_core::{
	Result, implement, trace,
	utils::{result::NotFound, stream::TryReadyExt},
};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	Event,
	pdu::{PduCount, PduEvent},
};

use super::{RawPduId, bias_count};
use crate::rooms::search::indexed_text;

/// An event to purge, as its row reads under the event's lock.
///
/// `ts` and `text` come from that read, so the deindex removes the words the
/// event is indexed by now.
pub(super) struct Purge<'a> {
	pub(super) room_id: &'a RoomId,
	pub(super) pdu_id: &'a RawPduId,
	pub(super) event_id: &'a EventId,
	pub(super) ts: u64,
	pub(super) text: Option<&'a str>,
}

/// Purges eligible room history strictly before a timeline count.
///
/// State events are preserved, and locally sent events remain unless
/// `delete_local_events` is set. Forward extremities are untouched, while
/// search, relation, and retained-original data are removed for each deleted
/// event; an error can stop the operation after partial progress. Purge holds
/// each event's evaluation lock and the room's insert lock while it deletes the
/// event's row, its search rows and its outstanding obligations in one write.
/// The insert lock keeps a thread root or a relation's target in place from an
/// append's lookup through its commit.
#[implement(super::Service)]
pub async fn purge_history(
	&self,
	room_id: &RoomId,
	until: PduCount,
	delete_local_events: bool,
) -> Result<usize> {
	let shortroomid = self
		.services
		.short
		.get_shortroomid(room_id)
		.await?;

	let start = self
		.count_to_id(room_id, PduCount::min(), Direction::Forward)
		.await?;

	let prefix = start.shortroomid();

	self.db
		.pduid_pdu
		.raw_stream_from(&start)
		.ready_try_take_while(move |kv| {
			let (key, _) = *kv;
			Ok(key.starts_with(&prefix) && RawPduId::from(key).pdu_count() < until)
		})
		.try_fold(0_usize, async |purged, (key, value)| {
			let pdu = serde_json::from_slice::<PduEvent>(value)?;

			if pdu.state_key.is_some()
				|| (!delete_local_events && self.services.globals.user_is_local(&pdu.sender))
			{
				return Ok(purged);
			}

			let raw_id = RawPduId::from(key);
			let count = raw_id.pdu_count();
			let event_id = pdu.event_id();
			let _event = self.mutex_event.lock(event_id).await;

			// Another purge may have taken the row while this one waited, and a
			// redaction may have rewritten it, so its words are read again.
			let Some(current) = self.get_pdu_from_id(&raw_id).await.present()? else {
				return Ok(purged);
			};

			let text = indexed_text(current.kind(), current.content());
			let purge = Purge {
				room_id,
				pdu_id: &raw_id,
				event_id,
				ts: current.origin_server_ts.into(),
				text: text.as_deref(),
			};

			let insert_lock = self.mutex_insert.lock(room_id).await;

			self.purge_txn(purge).execute();
			drop(insert_lock);

			self.services
				.pdu_metadata
				.purge_event_relations(shortroomid, count, room_id, event_id)
				.await;

			self.services.retention.purge_original(event_id);

			trace!(?event_id, ?room_id, "Purged");

			Ok(purged.saturating_add(1))
		})
		.await
}

/// Builds the write that deletes a purged event: its row, its id mappings, its
/// timestamp index entry, its outstanding obligations and its search rows.
#[implement(super::Service)]
pub(super) fn purge_txn(&self, Purge { room_id, pdu_id, event_id, ts, text }: Purge<'_>) -> Txn {
	let mut txn = self.db.db.txn();

	txn.del_raw(&self.db.pduid_pdu, pdu_id);
	txn.del_raw(&self.db.eventid_pduid, event_id);
	txn.del_raw(&self.db.eventid_outlierpdu, event_id);
	txn.del(&self.db.roomid_tscount_pducount, (room_id, ts, bias_count(pdu_id.count())));

	self.services.obligations.purge(&mut txn, pdu_id);

	if let Some(text) = text {
		self.services
			.search
			.stage_deindex(&mut txn, pdu_id, text);
	}

	txn
}
