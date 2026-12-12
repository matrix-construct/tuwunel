//! Streams, indexes, and deletes accepted room timeline rows.
//!
//! Directional scans use encoded room-local counts, while a secondary index
//! supports timestamp lookup. Decoded streams apply requester-specific event
//! presentation without changing which rows are selected.

use std::pin::pin;

use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{MilliSecondsSinceUnixEpoch, RoomId, UInt, UserId, api::Direction};
use tuwunel_core::{
	Result, at, err, implement, trace,
	utils::{
		result::NotFound,
		stream::{TryIgnore, TryReadyExt, TryWidebandExt},
	},
	warn,
};
use tuwunel_database::{Interfix, KeyVal, keyval::Val};
use tuwunel_matrix::pdu::{PduCount, PduEvent};

use super::{PduId, RawPduId};

/// Standard item yielded by decoded room timeline streams.
///
/// The count is the event's room-local pagination token. The producer
/// determines whether the decoded PDU receives presentation adjustments.
pub type PdusIterItem = (PduCount, PduEvent);

/// Converts a signed PDU-count encoding into ordered offset-binary form.
///
/// The transformation preserves signed numeric ordering in unsigned database
/// keys, placing negative backfilled counts before positive normal counts.
#[must_use]
pub fn bias_count(count: [u8; 8]) -> u64 {
	i64::from_be_bytes(count)
		.wrapping_sub(i64::MIN)
		.cast_unsigned()
}

/// Deletes every accepted timeline row belonging to a room.
///
/// Each event's accepted row, ID mapping, outlier copy, and timestamp index are
/// removed in one transaction. An error stops the scan after any prior events
/// were already removed, and metadata owned by other services is not purged.
#[implement(super::Service)]
pub async fn delete_pdus(&self, room_id: &RoomId) -> Result {
	let current = self
		.count_to_id(room_id, PduCount::min(), Direction::Forward)
		.await?;

	let prefix = current.shortroomid();
	self.db
		.pduid_pdu
		.raw_stream_from(&current)
		.ready_try_take_while(move |(key, _)| Ok(key.starts_with(&prefix)))
		.ready_try_for_each(move |(key, value)| {
			let pdu = serde_json::from_slice::<PduEvent>(value)?;
			let ts: u64 = pdu.origin_server_ts.into();
			let event_id = &pdu.event_id;

			let mut txn = self.db.db.txn();

			txn.del_raw(&self.db.pduid_pdu, key);
			txn.del_raw(&self.db.eventid_pduid, event_id);
			txn.del_raw(&self.db.eventid_outlierpdu, event_id);

			let room_id_ts_key = (room_id, ts, bias_count(RawPduId::from(key).count()));
			txn.del(&self.db.roomid_tscount_pducount, room_id_ts_key);

			txn.execute();

			trace!(?event_id, ?room_id, ?ts, ?key, "Removed");

			Ok(())
		})
		.await
}

/// Streams decoded room events from the timestamp index in one direction.
///
/// The timestamp boundary is inclusive. `user_id` controls sender-only
/// unsigned fields, while event age is always updated. It does not filter
/// which events are yielded.
#[implement(super::Service)]
pub fn pdus_near_ts(
	&self,
	user_id: Option<&UserId>,
	room_id: &RoomId,
	ts: MilliSecondsSinceUnixEpoch,
	dir: Direction,
) -> impl Stream<Item = Result<PdusIterItem>> + Send {
	self.pdu_ids_near_ts(room_id, ts, dir)
		.map_ok(|(ts, pdu_id)| (ts, pdu_id.into()))
		.wide_and_then(async |(_, pdu_id): (_, RawPduId)| {
			self.get_pdu_from_id(&pdu_id)
				.map_ok(|pdu| (pdu_id, pdu))
				.await
		})
		.map_ok(move |item| Self::each_pdu(item, user_id))
}

/// Streams timestamp and PDU-ID pairs from the room timestamp index.
///
/// Forward scans begin at the first row at or after the timestamp, while
/// backward scans begin at the first row at or before it. Only rows for the
/// requested room are yielded.
#[implement(super::Service)]
pub fn pdu_ids_near_ts(
	&self,
	room_id: &RoomId,
	ts: MilliSecondsSinceUnixEpoch,
	dir: Direction,
) -> impl Stream<Item = Result<(MilliSecondsSinceUnixEpoch, PduId)>> + Send {
	use Direction::{Backward, Forward};

	type KeyVal<'a> = ((&'a RoomId, UInt, u64), i64);

	let ts: u64 = ts.get().into();

	self.services
		.short
		.get_shortroomid(room_id)
		.map_err(|e| err!(Request(NotFound("Room not found: {e:?}"))))
		.map_ok(move |shortroomid| {
			match dir {
				| Forward => self
					.db
					.roomid_tscount_pducount
					.stream_from(&(room_id, ts, u64::MIN))
					.left_stream(),

				| Backward => self
					.db
					.roomid_tscount_pducount
					.rev_stream_from(&(room_id, ts, u64::MAX))
					.right_stream(),
			}
			.ready_try_take_while(
				move |((room_id_, ..), _): &KeyVal<'_>| Ok(room_id == *room_id_),
			)
			.map_ok(move |((_, ts, _), count)| {
				(MilliSecondsSinceUnixEpoch(ts), PduId { shortroomid, count: count.into() })
			})
		})
		.try_flatten_stream()
}

/// Reports whether a room has an accepted timeline event.
///
/// The room-keyed timestamp index is read, then the rows under the room's short
/// ID, so neither a lost short ID mapping nor an index missing rows written by
/// an older release hides the room's events. A failed read is returned as the
/// error rather than taken for an absence.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn has_timeline_events(&self, room_id: &RoomId) -> Result<bool> {
	Ok(self.has_indexed_events(room_id).await? || self.has_stored_events(room_id).await?)
}

#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn has_indexed_events(&self, room_id: &RoomId) -> Result<bool> {
	let prefix = (room_id, Interfix);
	let keys = self
		.db
		.roomid_tscount_pducount
		.keys_prefix_raw(&prefix);

	pin!(keys)
		.try_next()
		.map_ok(|key| key.is_some())
		.await
}

/// Reports whether a room has an accepted event under its short room ID.
///
/// Checks the same rows as the metadata service's `exists`. A missing short
/// room ID or no row under it is `false`; any other failed read is returned as
/// the error.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn has_stored_events(&self, room_id: &RoomId) -> Result<bool> {
	let Some(shortroomid) = self
		.services
		.short
		.get_shortroomid(room_id)
		.await
		.present()?
	else {
		return Ok(false);
	};

	let keys = self.db.pduid_pdu.keys_prefix_raw(&shortroomid);

	pin!(keys)
		.try_next()
		.map_ok(|key| key.is_some())
		.await
}

/// Streams all accepted PDUs in a room in forward order.
///
/// The requesting user receives sender-only unsigned fields where
/// applicable. Unknown rooms and all per-item storage or decoding errors are
/// suppressed, producing only successfully presented events.
#[implement(super::Service)]
#[inline]
pub fn all_pdus<'a>(
	&'a self,
	user_id: &'a UserId,
	room_id: &'a RoomId,
) -> impl Stream<Item = PdusIterItem> + Send + 'a {
	self.pdus(Some(user_id), room_id, None)
		.ignore_err()
}

/// Streams accepted room events after an optional count in forward order.
///
/// The count boundary is exclusive and defaults to the minimum count. The
/// optional user controls presentation only; stream, storage, and decoding
/// errors remain visible to the caller.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn pdus<'a>(
	&'a self,
	user_id: Option<&'a UserId>,
	room_id: &'a RoomId,
	from: Option<PduCount>,
) -> impl Stream<Item = Result<PdusIterItem>> + Send + 'a {
	let from = from.unwrap_or_else(PduCount::min);
	self.count_to_id(room_id, from, Direction::Forward)
		.map_ok(move |current| {
			let prefix = current.shortroomid();
			self.db
				.pduid_pdu
				.raw_stream_from(&current)
				.ready_try_take_while(move |(key, _)| Ok(key.starts_with(&prefix)))
				.ready_and_then(move |item| Self::each_slice(item, user_id))
		})
		.try_flatten_stream()
}

/// Streams accepted room events before an optional count in reverse order.
///
/// The count boundary is exclusive and defaults to the maximum count. The
/// optional user controls presentation only; stream, storage, and decoding
/// errors remain visible to the caller.
#[implement(super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub fn pdus_rev<'a>(
	&'a self,
	user_id: Option<&'a UserId>,
	room_id: &'a RoomId,
	until: Option<PduCount>,
) -> impl Stream<Item = Result<PdusIterItem>> + Send + 'a {
	let until = match until.unwrap_or_else(PduCount::max) {
		// No row holds zero, and normal zero's key sorts below every backfilled row.
		| PduCount::Normal(0 | 1) => PduCount::Backfilled(0),
		| until => until,
	};

	self.count_to_id(room_id, until, Direction::Backward)
		.map_ok(move |current| {
			let prefix = current.shortroomid();
			self.db
				.pduid_pdu
				.rev_raw_stream_from(&current)
				.ready_try_take_while(move |(key, _)| Ok(key.starts_with(&prefix)))
				.ready_and_then(move |item| Self::each_slice(item, user_id))
		})
		.try_flatten_stream()
}

/// Streams raw JSON values from all accepted timeline rows.
///
/// Values borrow the database cursor and must be owned before they are retained
/// across another poll. Storage errors remain in the stream.
#[implement(super::Service)]
pub fn pdus_raw(&self) -> impl Stream<Item = Result<Val<'_>>> + Send {
	self.db.pduid_pdu.raw_stream().map_ok(at!(1))
}

/// Streams raw JSON values from all outlier rows.
///
/// Values borrow the database cursor and must be owned before they are retained
/// across another poll. Storage errors remain in the stream.
#[implement(super::Service)]
pub fn outlier_pdus_raw(&self) -> impl Stream<Item = Result<Val<'_>>> + Send {
	self.db
		.eventid_outlierpdu
		.raw_stream()
		.map_ok(at!(1))
}

#[implement(super::Service)]
fn each_slice((pdu_id, pdu): KeyVal<'_>, user_id: Option<&UserId>) -> Result<PdusIterItem> {
	let pdu_id: RawPduId = pdu_id.into();
	let pdu = serde_json::from_slice::<PduEvent>(pdu)?;

	Ok(Self::each_pdu((pdu_id, pdu), user_id))
}

#[implement(super::Service)]
fn each_pdu((pdu_id, pdu): (RawPduId, PduEvent), user_id: Option<&UserId>) -> PdusIterItem {
	(pdu_id.pdu_count(), pdu.served_to(user_id))
}
