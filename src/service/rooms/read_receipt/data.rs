use std::{collections::BTreeMap, sync::Arc};

use futures::{
	Stream, TryStreamExt,
	future::{join, try_join},
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, UserId,
	events::{AnySyncEphemeralRoomEvent, receipt::ReceiptEvent},
	serde::Raw,
};
use serde::{Deserialize, de::IgnoredAny};
use tuwunel_core::{
	Result, error, implement,
	result::NotFound,
	smallvec::SmallVec,
	trace,
	utils::{ReadyExt, TryReadyExt, stream::TryIgnore},
};
use tuwunel_database::{Deserialized, Interfix, Json, KeyBuf, Map, SEP, Txn, serialize_key};
use tuwunel_matrix::pdu::PduCount;

use super::{PrivateRead, ThreadKind};
use crate::globals::Permit;

pub(super) struct Data {
	roomuserid_privateread: Arc<Map>,
	roomuserid_lastprivatereadupdate: Arc<Map>,
	roomuserid_privatereadsync: Arc<Map>,
	services: Arc<crate::services::OnceServices>,
	readreceiptid_readreceipt: Arc<Map>,
}

pub(super) type ReceiptItem<'a> = (&'a UserId, u64, Raw<AnySyncEphemeralRoomEvent>);

/// Row shape shared by the active and mirrored private read maps.
type RowKv<'a> = ((&'a RoomId, &'a UserId, &'a str), (u64, Option<u64>));

/// Receipt rows an accepted update replaces.
///
/// A user normally holds one row per thread context; an unthreaded sweep can
/// also catch a pre-MSC3771 row, and that second key spills to the heap.
type Superseded = SmallVec<[KeyBuf; 1]>;

/// Announced snapshot rows an announced write replaces: one per thread context
/// the user has announced, usually one.
type SyncRows = SmallVec<[KeyBuf; 1]>;

const COUNT_BYTES: usize = size_of::<u64>();

/// One private read marker's key parts and value, `(count, ts millis)`.
#[derive(Clone, Copy)]
struct Marker<'a> {
	room_id: &'a RoomId,
	user_id: &'a UserId,
	thread_kind: &'a str,
	value: (u64, u64),
}

/// What an advancing private read marker write replaces.
///
/// An announced write bumps the sync gate even when no stale snapshot row is
/// left to delete.
pub(super) enum Advance {
	/// An unannounced write leaves the sync snapshot alone.
	Unannounced,

	/// An announced write replaces these snapshot rows.
	Announced(SyncRows),
}

/// Minimal read-back of a stored receipt row.
///
/// Only the content's event ids are read, so the reject path never
/// materializes the receipts themselves. The wire shape is a JSON object,
/// which no set type can express, hence the zero-sized value.
#[derive(Deserialize)]
#[expect(clippy::zero_sized_map_values)]
struct StoredContent {
	content: BTreeMap<OwnedEventId, IgnoredAny>,
}

impl Data {
	pub(super) fn new(args: &crate::Args<'_>) -> Self {
		let db = &args.db;
		Self {
			roomuserid_privateread: db["roomuserid_privateread"].clone(),
			roomuserid_lastprivatereadupdate: db["roomuserid_lastprivatereadupdate"].clone(),
			roomuserid_privatereadsync: db["roomuserid_privatereadsync"].clone(),
			readreceiptid_readreceipt: db["readreceiptid_readreceipt"].clone(),
			services: args.services.clone(),
		}
	}

	/// Stores `event` as the user's receipt for its thread context, reporting
	/// whether it advanced.
	///
	/// A receipt naming the stored event, or an earlier one, is rejected
	/// without allocating a stream position or writing anything. An accepted
	/// receipt replaces every superseded row in one transaction.
	#[inline]
	pub(super) async fn readreceipt_update(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
		event: &ReceiptEvent,
	) -> bool {
		// Remote-supplied content reaches this sink over federation, so an
		// empty receipt is rejected rather than stored as an unreadable row.
		let Some(event_id) = event.content.keys().next() else {
			return false;
		};

		let thread_kind = event_thread_kind(event);
		let context = serialize_key((user_id, thread_kind))
			.expect("failed to serialize receipt thread context");

		// A bare room-id prefix also matches longer room ids, whose rows sort
		// below ours in reverse iteration and would be reaped by the sweep.
		let room_prefix =
			serialize_key((room_id, Interfix)).expect("failed to serialize receipt room prefix");

		let last_possible_key = (room_id, u64::MAX);
		let (superseded, current) = self
			.readreceiptid_readreceipt
			.rev_stream_from_raw(&last_possible_key)
			.ignore_err()
			.ready_take_while(|(key, _)| key.starts_with(room_prefix.as_slice()))
			.ready_filter(|(key, _)| supersedes(&context, key, &room_prefix))
			.ready_fold((Superseded::new(), None), |(mut superseded, current), (key, val)| {
				let current = superseded
					.is_empty()
					.then_some(val)
					.and_then(stored_event_id)
					.or(current);

				superseded.push(key.into());

				(superseded, current)
			})
			.await;

		if !self
			.receipt_advanced(current.as_deref(), event_id)
			.await
		{
			return false;
		}

		let count = self.services.globals.next_count();
		let latest_id = (room_id, *count, user_id, thread_kind);

		let mut txn = superseded
			.iter()
			.fold(self.services.db.txn(), |mut txn, key| {
				txn.del_raw(&self.readreceiptid_readreceipt, key);
				txn
			});

		txn.put(&self.readreceiptid_readreceipt, latest_id, Json(event));
		txn.execute();

		true
	}

	/// Whether a receipt for `incoming` supersedes the stored one at
	/// `current`.
	///
	/// An identical event id never advances. A position that does not resolve
	/// to a known PDU falls through to acceptance, so a receipt this server
	/// cannot order is never silently dropped.
	pub(super) async fn receipt_advanced(
		&self,
		current: Option<&EventId>,
		incoming: &EventId,
	) -> bool {
		match current {
			| None => true,
			| Some(current) if current == incoming => false,
			| Some(current) => {
				let (current, incoming) = join(
					self.services.timeline.get_pdu_count(current),
					self.services.timeline.get_pdu_count(incoming),
				)
				.await;

				position_advances(current.ok(), incoming.ok())
			},
		}
	}

	#[inline]
	pub(super) fn readreceipts_since<'a>(
		&'a self,
		room_id: &'a RoomId,
		since: u64,
		to: Option<u64>,
	) -> impl Stream<Item = ReceiptItem<'_>> + Send + 'a {
		self.readreceipts_since_fallible(room_id, since, to)
			.ignore_err()
	}

	#[inline]
	pub(super) fn readreceipts_since_fallible<'a>(
		&'a self,
		room_id: &'a RoomId,
		since: u64,
		to: Option<u64>,
	) -> impl Stream<Item = Result<ReceiptItem<'_>>> + Send + 'a {
		// 4-tuple key: pre-MSC3771 rows deserialize with `&str` tail empty.
		type Key<'a> = (&'a RoomId, u64, &'a UserId, &'a str);
		type KeyVal<'a> = (Key<'a>, CanonicalJsonObject);

		let after_since = since.saturating_add(1); // +1 so we don't send the event at since
		let first_possible_edu = (room_id, after_since);

		self.readreceiptid_readreceipt
			.stream_from(&first_possible_edu)
			.ready_try_take_while(move |((r, c, ..), _): &KeyVal<'_>| {
				Ok(*r == room_id && to.is_none_or(|to| *c <= to))
			})
			.ready_and_then(move |((_, count, user_id, _), mut json): KeyVal<'_>| {
				json.remove("room_id");

				let event = serde_json::value::to_raw_value(&json)?;

				Ok((user_id, count, Raw::from_json(event)))
			})
	}

	/// Latest unthreaded (legacy 2-tuple) private read: `(pdu count, receipt ts
	/// millis)`. `ts` is `None` for rows written before the ts tail was added.
	#[inline]
	pub(super) async fn private_read_get_count(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<(u64, Option<u64>)> {
		let key = (room_id, user_id);
		self.roomuserid_privateread
			.qry(&key)
			.await
			.deserialized()
	}

	#[inline]
	pub(super) async fn private_read_sync_get_count(
		&self,
		room_id: &RoomId,
		user_id: &UserId,
	) -> Result<(u64, Option<u64>)> {
		let key = (room_id, user_id, "");
		self.roomuserid_privatereadsync
			.qry(&key)
			.await
			.deserialized()
	}

	#[inline]
	pub(super) fn private_read_threaded_stream<'a>(
		&'a self,
		room_id: &'a RoomId,
		user_id: &'a UserId,
	) -> impl Stream<Item = (ThreadKind, u64, Option<u64>)> + Send + 'a {
		private_read_row_stream(&self.roomuserid_privateread, room_id, user_id).ignore_err()
	}

	#[inline]
	pub(super) fn private_read_sync_stream_fallible<'a>(
		&'a self,
		room_id: &'a RoomId,
		user_id: &'a UserId,
	) -> impl Stream<Item = Result<(ThreadKind, u64, Option<u64>)>> + Send + 'a {
		private_read_row_stream(&self.roomuserid_privatereadsync, room_id, user_id)
	}

	#[inline]
	pub(super) async fn private_read_sync_update_fallible(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> Result<u64> {
		let key = (room_id, user_id);
		self.roomuserid_privatereadsync
			.qry(&key)
			.await
			.deserialized()
			.optional()
			.map(|count| count.unwrap_or(0))
	}

	#[inline]
	pub(super) async fn last_privateread_update(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> u64 {
		self.last_privateread_update_fallible(user_id, room_id)
			.await
			.unwrap_or_default()
	}

	#[inline]
	pub(super) async fn last_privateread_update_fallible(
		&self,
		user_id: &UserId,
		room_id: &RoomId,
	) -> Result<u64> {
		let key = (room_id, user_id);
		self.roomuserid_lastprivatereadupdate
			.qry(&key)
			.await
			.deserialized()
			.optional()
			.map(|count| count.unwrap_or(0))
	}

	#[inline]
	pub(super) async fn delete_all_read_receipts(&self, room_id: &RoomId) -> Result {
		let prefix = (room_id, Interfix);

		self.roomuserid_privateread
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.ready_for_each(|key| {
				trace!("Removing key: {key:?}");
				self.roomuserid_privateread.remove(key);
			})
			.await;

		self.roomuserid_lastprivatereadupdate
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.ready_for_each(|key| {
				trace!("Removing key: {key:?}");
				self.roomuserid_lastprivatereadupdate.remove(key);
			})
			.await;

		self.roomuserid_privatereadsync
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.ready_for_each(|key| {
				trace!("Removing key: {key:?}");
				self.roomuserid_privatereadsync.remove(key);
			})
			.await;

		self.readreceiptid_readreceipt
			.keys_prefix_raw(&prefix)
			.ignore_err()
			.ready_for_each(|key| {
				trace!("Removing key: {key:?}");
				self.readreceiptid_readreceipt.remove(key);
			})
			.await;

		Ok(())
	}
}

/// Whether a private read marker write advances, and what it replaces.
///
/// Returns `None` when the stored position is at or beyond `count`, or when an
/// announced write cannot read its sync snapshot.
#[implement(Data)]
pub(super) async fn private_read_advance(
	&self,
	PrivateRead {
		room_id,
		user_id,
		count,
		thread,
		announce,
		..
	}: PrivateRead<'_>,
) -> Option<Advance> {
	let thread_kind = thread.as_str().unwrap_or_default();

	if self
		.private_read_position(room_id, user_id, thread_kind)
		.await
		.is_ok_and(|(stored, _)| count <= stored)
	{
		return None;
	}

	match announce {
		| false => Some(Advance::Unannounced),
		| true => self
			.stale_sync_rows(room_id, user_id, thread_kind)
			.await
			.inspect_err(|error| error!(?error, "Failed to read the private read sync snapshot."))
			.ok()
			.map(Advance::Announced),
	}
}

/// Private read position for an exact `(room, user, thread)` context.
///
/// An unthreaded context reads the legacy 2-tuple row; a threaded one
/// reads its own 3-tuple row.
#[implement(Data)]
#[inline]
async fn private_read_position(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	thread_kind: &str,
) -> Result<(u64, Option<u64>)> {
	match thread_kind.is_empty() {
		| true =>
			self.private_read_get_count(room_id, user_id)
				.await,
		| false => self
			.roomuserid_privateread
			.qry(&(room_id, user_id, thread_kind))
			.await
			.deserialized(),
	}
}

/// The announced sync snapshot's rows an announced write replaces: every one
/// but the row it rewrites, for an unthreaded write or a stale snapshot, and
/// none otherwise.
#[implement(Data)]
async fn stale_sync_rows(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	thread_kind: &str,
) -> Result<SyncRows> {
	let stale = thread_kind.is_empty() || {
		let (gate, snapshot) = try_join(
			self.last_privateread_update_fallible(user_id, room_id),
			self.private_read_sync_update_fallible(user_id, room_id),
		)
		.await?;

		gate != snapshot
	};

	if !stale {
		return Ok(SyncRows::new());
	}

	let prefix = (room_id, user_id, Interfix);
	let rewritten = serialize_key((room_id, user_id, thread_kind))
		.expect("failed to serialize private read sync key");

	self.roomuserid_privatereadsync
		.keys_prefix_raw(&prefix)
		.ready_try_filter(|key| *key != rewritten.as_slice())
		.map_ok(Into::into)
		.try_collect()
		.await
}

/// Stages an advancing private read marker write into a transaction.
///
/// Unthreaded writes use the legacy 2-tuple `(room, user)` key shape and sweep
/// any pre-existing per-thread rows so the room-wide receipt supersedes prior
/// thread state. Threaded writes (Main, Thread, custom) use a 3-tuple `(room,
/// user, thread_kind)` key disjoint from the legacy row by trailing separator.
/// The sync gate (`roomuserid_lastprivatereadupdate`) stays 2-tuple and bumps
/// only for an announced write, whose returned permit holds the gate's sequence
/// number until it drops, so the caller keeps it through the commit; the
/// mirrored snapshot keeps notification-only writes from altering a sync
/// snapshot without changing its version.
#[implement(Data)]
pub(super) async fn stage_private_read(
	&self,
	txn: Txn,
	PrivateRead { room_id, user_id, count, ts, thread, .. }: PrivateRead<'_>,
	advance: Advance,
) -> (Txn, Option<Permit>) {
	let thread_kind = thread.as_str().unwrap_or_default();
	let marker = Marker {
		room_id,
		user_id,
		thread_kind,
		value: (count, u64::from(ts.get())),
	};

	let txn = self
		.sweep_thread_private_reads(
			&self.roomuserid_privateread,
			room_id,
			user_id,
			thread_kind,
			txn,
		)
		.await;

	let (txn, permit) = match advance {
		| Advance::Unannounced => (txn, None),
		| Advance::Announced(stale) => {
			let permit = self.services.globals.next_count();

			(self.stage_announcement(txn, marker, *permit, &stale), Some(permit))
		},
	};

	(self.stage_marker(txn, marker), permit)
}

/// Queues deletion of the per-thread private read rows for `(room, user)`.
///
/// Only an unthreaded write sweeps, since its room-wide receipt supersedes
/// prior thread state; a threaded write touches only its own row.
#[implement(Data)]
#[inline]
async fn sweep_thread_private_reads(
	&self,
	map: &Arc<Map>,
	room_id: &RoomId,
	user_id: &UserId,
	thread_kind: &str,
	txn: Txn,
) -> Txn {
	if !thread_kind.is_empty() {
		return txn;
	}

	let prefix = (room_id, user_id, Interfix);

	map.keys_prefix_raw(&prefix)
		.ignore_err()
		.ready_fold(txn, |mut txn, key| {
			txn.del_raw(map, key);
			txn
		})
		.await
}

/// Stages an announced write's sync gate and snapshot at `version`, replacing
/// the stale snapshot rows.
#[implement(Data)]
fn stage_announcement(
	&self,
	txn: Txn,
	marker: Marker<'_>,
	version: u64,
	stale: &[KeyBuf],
) -> Txn {
	let snapshot = &self.roomuserid_privatereadsync;
	let txn = stale.iter().fold(txn, |mut txn, key| {
		txn.del_raw(snapshot, key);
		txn
	});

	self.stage_gate(txn, marker, version)
}

#[implement(Data)]
fn stage_gate(
	&self,
	mut txn: Txn,
	Marker { room_id, user_id, thread_kind, value }: Marker<'_>,
	version: u64,
) -> Txn {
	txn.put(&self.roomuserid_lastprivatereadupdate, (room_id, user_id), version);
	txn.put(&self.roomuserid_privatereadsync, (room_id, user_id), version);
	txn.put(&self.roomuserid_privatereadsync, (room_id, user_id, thread_kind), value);
	txn
}

/// The timestamp follows the count, so older count-only rows still decode,
/// with `None`.
#[implement(Data)]
fn stage_marker(
	&self,
	mut txn: Txn,
	Marker { room_id, user_id, thread_kind, value }: Marker<'_>,
) -> Txn {
	match thread_kind.is_empty() {
		| true => txn.put(&self.roomuserid_privateread, (room_id, user_id), value),
		| false => txn.put(&self.roomuserid_privateread, (room_id, user_id, thread_kind), value),
	}

	txn
}

/// Per-thread marker rows under `(room, user)` in `map`.
///
/// Active markers in the live store and announced markers in the sync mirror
/// share one row shape, keyed by thread kind.
fn private_read_row_stream<'a>(
	map: &'a Arc<Map>,
	room_id: &'a RoomId,
	user_id: &'a UserId,
) -> impl Stream<Item = Result<(ThreadKind, u64, Option<u64>)>> + Send + 'a {
	let prefix = (room_id, user_id, Interfix);

	map.stream_prefix(&prefix)
		.map_ok(|((_, _, kind), (count, ts)): RowKv<'_>| (ThreadKind::from(kind), count, ts))
}

/// Tag string used in the storage key to discriminate receipts per thread.
/// Empty for `Unthreaded`, `"main"` for `Main`, the event-id string for
/// `Thread(...)` (event ids start with `$`, so the values are mutually
/// exclusive). Custom variants reuse their string form; the C/S boundary
/// rejects them, but federation receipts may still carry them through.
///
/// Reads only the first `(event_id, type, user)` triple. All callers
/// build single-entry receipts (one event id, one type, one user); a
/// debug assertion catches future regressions. An entirely empty event
/// or one whose only receipt lacks a thread field falls back to `""`.
///
/// Appended to the receipt-row key as a tolerant trailing field. Pre-
/// MSC3771 rows have no trailing kind; they round-trip as `""`.
fn event_thread_kind(event: &ReceiptEvent) -> &str {
	debug_assert!(
		event
			.content
			.values()
			.all(|by_type| by_type.len() == 1
				&& by_type.values().all(|by_user| by_user.len() == 1))
			&& event.content.len() == 1,
		"receipt event must carry exactly one (event_id, type, user) triple"
	);

	event
		.content
		.values()
		.next()
		.and_then(|by_type| by_type.values().next())
		.and_then(|by_user| by_user.values().next())
		.and_then(|receipt| receipt.thread.as_str())
		.unwrap_or_default()
}

/// Whether a receipt for `context` replaces the row stored under `key`.
///
/// `context` is a serialized user and thread kind, which end a key after its
/// room and stream count. A row from before MSC3771 ends at its user, and only
/// an unthreaded receipt replaces it. The whole field is compared, because a
/// thread kind or a historical user ID may itself end in another user's ID.
pub(super) fn supersedes(context: &[u8], key: &[u8], room_prefix: &[u8]) -> bool {
	key.strip_prefix(room_prefix)
		.and_then(<[u8]>::split_first_chunk)
		.and_then(|(_count, rest): (&[u8; COUNT_BYTES], &[u8])| rest.strip_prefix(&[SEP]))
		.is_some_and(|held| held == context || context.strip_suffix(&[SEP]) == Some(held))
}

/// First event id named by a stored receipt row.
///
/// `None` when the row does not deserialize, which the caller treats as an
/// unknown position and accepts, replacing the row.
fn stored_event_id(val: &[u8]) -> Option<OwnedEventId> {
	serde_json::from_slice::<StoredContent>(val)
		.ok()?
		.content
		.into_keys()
		.next()
}

/// Whether an incoming receipt position strictly advances the stored one.
///
/// An unresolved position on either side accepts. `PduCount` ordering places
/// backfilled events below normal ones, so no separate branch is needed.
pub(super) fn position_advances(current: Option<PduCount>, incoming: Option<PduCount>) -> bool {
	current
		.zip(incoming)
		.is_none_or(|(current, incoming)| incoming > current)
}
