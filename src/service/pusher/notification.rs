use std::{collections::BTreeMap, fmt::Debug, sync::Arc};

use futures::{StreamExt, stream::select};
use ruma::{EventId, OwnedEventId, RoomId, UserId, events::receipt::ReceiptThread};
use serde::Serialize;
use tuwunel_core::{
	Error, Result, implement, trace,
	utils::{
		BoolExt,
		bytes::{escape_bytes, u64_from_bytes},
		result::NotFound,
		stream::{BroadbandExt, ReadyExt, TryIgnore},
	},
	warn,
};
use tuwunel_database::{
	Deserialized, Ignore, IgnoreAll, Interfix, KeyBuf, Map, Txn,
	deserialize_from_slice as deserialize_key,
};
use tuwunel_matrix::{Event, pdu::PduCount};

use super::Counters;

/// Per-thread unread counts: `(notification, highlight)` keyed by thread root.
type ThreadCounts = BTreeMap<OwnedEventId, (u64, u64)>;

/// Per-thread last-read counts keyed by thread root.
///
/// Sync compares each count against its window to tell whether a thread's zero
/// is news to the client.
type ThreadLastReads = BTreeMap<OwnedEventId, u64>;

/// Stands in a thread's place in the key of the stamp that keeps a user's last
/// unthreaded reset of a room, once a main-timeline one has moved the room's
/// stamp past it.
///
/// It is no event ID, so it never names a thread. An unthreaded reset, which
/// makes the room's stamp the last unthreaded one again, sweeps it with the
/// threads' stamps.
pub(super) const UNTHREADED: &str = "unthreaded";

/// One user's counts in one room, cleared by a write through a position.
///
/// An append stamps its event's own count, which commits with the event; a
/// receipt stamps a count taken under the user's notification counter lock.
#[derive(Clone, Copy, Debug)]
pub struct Reset<'a> {
	/// The user whose counts clear.
	pub user_id: &'a UserId,

	/// The room they clear in.
	pub room_id: &'a RoomId,

	/// The receipt's thread: `Main` clears the main timeline, `Thread` one
	/// thread, any other both and every thread.
	pub thread: &'a ReceiptThread,

	/// The position read through, stamped as the cleared timeline's last read.
	pub stamp: u64,
}

/// Reset the room's main-timeline notification counts.
///
/// The last-read stamp gates sync output; callers dispatch the badge refresh
/// after every reset.
#[implement(super::Service)]
pub async fn reset_notification_counts(&self, user_id: &UserId, room_id: &RoomId) {
	self.reset_notification_counts_for_thread(user_id, room_id, None, &ReceiptThread::Main)
		.await;
}

/// Dispatcher: route a receipt's `ReceiptThread` to the matching reset path.
///
/// `Unthreaded` clears all room and thread counts; `Main` clears only the
/// main-timeline counts; `Thread(id)` clears just that thread unless the
/// acknowledged event is the thread root. `None` denotes a non-receipt reset.
/// The reset is one write under the user's notification counter lock, stamped
/// with a count taken under it, so stamps reach the database in count order.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn reset_notification_counts_for_thread(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	acknowledged: Option<&EventId>,
	thread: &ReceiptThread,
) {
	if matches!(thread, ReceiptThread::Thread(root) if acknowledged == Some(root)) {
		return;
	}

	let counters = self
		.lock_counters([(room_id.to_owned(), user_id.to_owned())])
		.await;

	let stamp = self.services.globals.next_count();
	let reset = Reset { user_id, room_id, thread, stamp: *stamp };

	self.stage_reset(self.db.db.txn(), &counters, reset)
		.await
		.execute();

	drop(counters);
	self.clear_covered_pushes(reset);
}

/// Stages a reset into a write whose caller holds the user's notification
/// counter lock.
///
/// The counts zero and the stamp moves in that write, so they commit with
/// whatever else it carries. A main-timeline reset first keeps the last
/// unthreaded one's stamp, which still dates the threads it leaves alone; an
/// unthreaded reset also deletes that stamp and every thread's counts and stamp.
/// A thread key that fails to read is skipped, as a prefix delete skips it.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, txn, counters))]
pub async fn stage_reset(
	&self,
	txn: Txn,
	counters: &Counters,
	reset @ Reset { user_id, room_id, thread, .. }: Reset<'_>,
) -> Txn {
	debug_assert!(counters.covers(room_id, user_id), "the reset holds its counters");

	match thread {
		| ReceiptThread::Thread(root) => self.stage_thread_reset(txn, reset, root),
		| ReceiptThread::Main => {
			let txn = self.keep_unthreaded_stamp(txn, reset).await;

			self.stage_room_reset(txn, reset)
		},
		| _ =>
			self.stage_thread_sweeps(self.stage_room_reset(txn, reset), user_id, room_id)
				.await,
	}
}

/// Keeps the user's last unthreaded reset of the room before a main-timeline
/// one moves the room's stamp.
///
/// The room's stamp is the last unthreaded one until the first main-timeline
/// reset after it, which copies it aside, zero for a user without one; later
/// ones find it kept. A stamp older than this row may record a main-timeline
/// reset, which leaves earlier redacted thread events counted. A stamp that
/// fails to read is not an absent one, so nothing is kept over or from it.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn keep_unthreaded_stamp(
	&self,
	txn: Txn,
	Reset { user_id, room_id, .. }: Reset<'_>,
) -> Txn {
	let reads = &self.db.roomuserid_lastnotificationread;

	if !txn
		.qry(reads, &(room_id, user_id, UNTHREADED))
		.await
		.is_missing()
	{
		return txn;
	}

	let stamp: Result<Option<u64>> = txn
		.qry(reads, &(room_id, user_id))
		.await
		.deserialized()
		.present();

	match stamp {
		| Ok(stamp) => self.stage_kept_stamp(txn, user_id, room_id, stamp.unwrap_or(0)),
		| Err(_) => txn,
	}
}

#[implement(super::Service)]
fn stage_kept_stamp(&self, mut txn: Txn, user_id: &UserId, room_id: &RoomId, stamp: u64) -> Txn {
	let key = (room_id, user_id, UNTHREADED);

	txn.put(&self.db.roomuserid_lastnotificationread, key, stamp);
	txn
}

#[implement(super::Service)]
fn stage_room_reset(
	&self,
	mut txn: Txn,
	Reset { user_id, room_id, stamp, .. }: Reset<'_>,
) -> Txn {
	txn.put(&self.db.userroomid_notificationcount, (user_id, room_id), 0_u64);
	txn.put(&self.db.userroomid_highlightcount, (user_id, room_id), 0_u64);
	txn.put(&self.db.roomuserid_lastnotificationread, (room_id, user_id), stamp);
	txn
}

#[implement(super::Service)]
fn stage_thread_reset(
	&self,
	mut txn: Txn,
	Reset { user_id, room_id, stamp, .. }: Reset<'_>,
	root: &EventId,
) -> Txn {
	txn.put(&self.db.userroomid_notificationcount, (user_id, room_id, root), 0_u64);
	txn.put(&self.db.userroomid_highlightcount, (user_id, room_id, root), 0_u64);
	txn.put(&self.db.roomuserid_lastnotificationread, (room_id, user_id, root), stamp);
	txn
}

/// Stages the deletion of every thread's counts and stamp for this user and
/// room, and of the kept unthreaded stamp.
///
/// The `Interfix` prefix excludes the main rows.
#[implement(super::Service)]
async fn stage_thread_sweeps(&self, txn: Txn, user_id: &UserId, room_id: &RoomId) -> Txn {
	let userroom_prefix = (user_id, room_id, Interfix);
	let roomuser_prefix = (room_id, user_id, Interfix);

	let txn = stage_sweep(txn, &self.db.userroomid_notificationcount, &userroom_prefix).await;
	let txn = stage_sweep(txn, &self.db.userroomid_highlightcount, &userroom_prefix).await;

	stage_sweep(txn, &self.db.roomuserid_lastnotificationread, &roomuser_prefix).await
}

async fn stage_sweep<P>(txn: Txn, map: &Arc<Map>, prefix: &P) -> Txn
where
	P: Serialize + Debug + Sync,
{
	map.keys_prefix_raw(prefix)
		.ignore_err()
		.ready_fold(txn, |mut txn, key| {
			txn.del_raw(map, key);
			txn
		})
		.await
}

/// Drops the suppressed pushes a committed reset covers: those of the room
/// older than its stamp.
///
/// A self-membership event at the stamp keeps its alert. A thread reset drops
/// none, since the queue is kept per room.
#[implement(super::Service)]
pub fn clear_covered_pushes(&self, Reset { user_id, room_id, thread, stamp }: Reset<'_>) {
	if matches!(thread, ReceiptThread::Thread(_)) {
		return;
	}

	let removed = self.clear_suppressed_room(user_id, room_id, PduCount::Normal(stamp));

	if removed > 0 {
		trace!(?user_id, ?room_id, removed, "Cleared suppressed push events after read");
	}
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self), ret(level = "trace"))]
pub async fn notification_count(&self, user_id: &UserId, room_id: &RoomId) -> u64 {
	let key = (user_id, room_id);
	self.db
		.userroomid_notificationcount
		.qry(&key)
		.await
		.deserialized()
		.unwrap_or(0)
}

/// Return the user's account-wide unread notification count.
///
/// Joined main and thread rows contribute to a saturating total. A row whose
/// key or count cannot be read is logged and contributes nothing.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self), ret)]
pub async fn global_notification_count(&self, user_id: &UserId) -> u64 {
	self.db
		.userroomid_notificationcount
		.stream_prefix_raw(&(user_id, Interfix))
		.ignore_err()
		.ready_filter_map(|(key, count)| {
			let count = u64_from_bytes(count)
				.inspect_err(|error| warn_unreadable(key, error))
				.ok()?;

			count.gt(&0).then(|| (KeyBuf::from(key), count))
		})
		.broad_filter_map(async |(key, count)| {
			let (_, room_id, _): (Ignore, &RoomId, IgnoreAll) = deserialize_key(&key)
				.inspect_err(|error| warn_unreadable(&key, error))
				.ok()?;

			self.services
				.state_cache
				.is_joined(user_id, room_id)
				.await
				.then_some(count)
		})
		.ready_fold(0_u64, u64::saturating_add)
		.await
}

fn warn_unreadable(key: &[u8], error: &Error) {
	// Stock release builds strip `debug_warn!`, and nothing else would show this row.
	warn!(key = %escape_bytes(key), %error, "Skipping unreadable notification count.");
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self), ret(level = "trace"))]
pub async fn highlight_count(&self, user_id: &UserId, room_id: &RoomId) -> u64 {
	let key = (user_id, room_id);
	self.db
		.userroomid_highlightcount
		.qry(&key)
		.await
		.deserialized()
		.unwrap_or(0)
}

/// Per-thread `(notification, highlight)` counts for one room and user.
/// `Interfix` excludes the legacy 2-tuple main row from the scan; only
/// 3-tuple `(user, room, root)` rows match.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn thread_notification_counts(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> ThreadCounts {
	let prefix = (user_id, room_id, Interfix);
	let notifications = self
		.db
		.userroomid_notificationcount
		.stream_prefix(&prefix)
		.ignore_err()
		.map(notification_kv);

	let highlights = self
		.db
		.userroomid_highlightcount
		.stream_prefix(&prefix)
		.ignore_err()
		.map(highlight_kv);

	select(notifications, highlights)
		.ready_fold(ThreadCounts::default(), merge_thread_count)
		.await
}

fn notification_kv(
	(key, notifications): ((&UserId, &RoomId, OwnedEventId), u64),
) -> (OwnedEventId, (u64, u64)) {
	(key.2, (notifications, 0))
}

fn highlight_kv(
	(key, highlights): ((&UserId, &RoomId, OwnedEventId), u64),
) -> (OwnedEventId, (u64, u64)) {
	(key.2, (0, highlights))
}

fn merge_thread_count(
	mut counts: ThreadCounts,
	(root, (notifications, highlights)): (OwnedEventId, (u64, u64)),
) -> ThreadCounts {
	let entry = counts.entry(root).or_default();
	entry.0 = entry.0.saturating_add(notifications);
	entry.1 = entry.1.saturating_add(highlights);
	counts
}

/// Whether the user has read past one notified event.
///
/// The last unthreaded read covers every notification up to it. Past that one,
/// a notification in a thread is read once the thread's watermark passes it,
/// and one in the main timeline once the room's does. `count` is the event's
/// position, comparable with each.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip(self, event),
	fields(
		event_id = %event.event_id(),
	),
)]
pub async fn notification_read<E>(&self, user_id: &UserId, event: &E, count: u64) -> bool
where
	E: Event,
{
	let room_id = event.room_id();
	let room_read = self.room_read_past(user_id, room_id, count).await;

	if room_read && self.kept_read_past(user_id, room_id, count).await {
		return true;
	}

	let Some(thread_root) = self.services.threads.get_thread_id(event).await else {
		return room_read;
	};

	let thread_read = self
		.last_thread_notification_read(user_id, room_id, &thread_root)
		.await
		.is_ok_and(|last_read| last_read >= count);

	// An unthreaded read deletes the thread's watermark in the write that covers it.
	thread_read
		|| (self.room_read_past(user_id, room_id, count).await
			&& self.kept_read_past(user_id, room_id, count).await)
}

#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn room_read_past(&self, user_id: &UserId, room_id: &RoomId, count: u64) -> bool {
	self.last_notification_read(user_id, room_id)
		.await
		.is_ok_and(|last_read| last_read >= count)
}

/// Whether the unthreaded watermark kept apart covers a position, or none is
/// kept.
///
/// The room's watermark doubles as the unthreaded one until a main-timeline read
/// moves it and keeps the unthreaded one apart, both in one write. So a caller
/// looks the room's up first.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn kept_read_past(&self, user_id: &UserId, room_id: &RoomId, count: u64) -> bool {
	self.kept_unthreaded_read(user_id, room_id)
		.await
		.is_ok_and(|kept| kept.is_none_or(|kept| kept >= count))
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self), ret(level = "trace"))]
pub async fn last_notification_read(&self, user_id: &UserId, room_id: &RoomId) -> Result<u64> {
	let key = (room_id, user_id);
	self.db
		.roomuserid_lastnotificationread
		.qry(&key)
		.await
		.deserialized()
}

/// Read the last unthreaded watermark, kept once a main-timeline read moves the
/// room's past it.
///
/// `None` while the room's watermark is itself the last unthreaded one.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self), ret(level = "trace"))]
async fn kept_unthreaded_read(&self, user_id: &UserId, room_id: &RoomId) -> Result<Option<u64>> {
	let key = (room_id, user_id, UNTHREADED);

	self.db
		.roomuserid_lastnotificationread
		.qry(&key)
		.await
		.deserialized()
		.present()
}

/// Read the last notification watermark for one thread.
///
/// Uses the same room, user and thread key as thread count resets.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self), ret(level = "trace"))]
pub async fn last_thread_notification_read(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	thread_root: &EventId,
) -> Result<u64> {
	let key = (room_id, user_id, thread_root);

	self.db
		.roomuserid_lastnotificationread
		.qry(&key)
		.await
		.deserialized()
}

/// Per-thread last-read counts for one room and user.
///
/// `Interfix` keeps the scan to 3-tuple `(room, user, root)` rows; the legacy
/// 2-tuple main row is excluded by construction and lives behind
/// `last_notification_read`.
/// The kept unthreaded stamp shares the prefix and is passed over.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn thread_last_notification_reads(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
) -> ThreadLastReads {
	let prefix = (room_id, user_id, Interfix);
	self.db
		.roomuserid_lastnotificationread
		.stream_prefix(&prefix)
		.ignore_err()
		.ready_filter_map(|((_, _, root), count): ((Ignore, Ignore, &str), u64)| {
			root.ne(UNTHREADED)
				.and_then(|| OwnedEventId::try_from(root).ok())
				.map(|root| (root, count))
		})
		.collect()
		.await
}

#[implement(super::Service)]
pub async fn delete_room_notification_read(&self, room_id: &RoomId) -> Result {
	let key = (room_id, Interfix);
	self.db
		.roomuserid_lastnotificationread
		.keys_prefix_raw(&key)
		.ignore_err()
		.ready_for_each(|key| {
			trace!("Removing key: {key:?}");
			self.db
				.roomuserid_lastnotificationread
				.remove(key);
		})
		.await;

	Ok(())
}
