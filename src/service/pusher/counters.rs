use std::iter::empty;

use futures::StreamExt;
use ruma::{EventId, OwnedRoomId, OwnedUserId, RoomId, UserId};
use tuwunel_core::{
	Result, implement,
	smallvec::SmallVec,
	utils::{IterStream, MutexMapGuard},
};
use tuwunel_database::{Deserialized, Handle, KeyBuf, serialize_key};

use super::CountMutex;

/// The pair one counter lock is keyed by.
type Key = (OwnedRoomId, OwnedUserId);

/// The pairs of one acquisition, sorted and deduplicated; usually one.
type Keys = SmallVec<[Key; 1]>;

/// The guards over the pairs of one acquisition.
type Guards = SmallVec<[MutexMapGuard<Key, ()>; 1]>;

/// The notification counter lock of every `(room, user)` pair a write touches,
/// and the highlight counter lock of every pair whose highlight counter the
/// write increments, held until dropped.
///
/// The notification counter's read-modify-writes and resets serialize on a
/// lock per pair, so the staging helpers take this as proof the write holds
/// it. A write acquires its pairs once, notification class first, each class
/// in key order, so overlapping acquisitions never deadlock and a staged write
/// never waits on its own guard. The highlight counter's reset takes no lock.
pub struct Counters {
	notifications: Keys,
	highlights: Keys,
	_notification_guards: Guards,
	_highlight_guards: Guards,
}

/// Acquires the notification counter lock of every pair, in key order.
///
/// A pair given more than once is locked once.
#[implement(super::Service)]
pub async fn lock_counters<Pairs>(&self, pairs: Pairs) -> Counters
where
	Pairs: IntoIterator<Item = Key>,
{
	self.lock_counter_classes(pairs, empty()).await
}

/// Acquires the notification counter lock of every pair in `pairs`, then the
/// highlight counter lock of every pair in `highlights`, each in key order.
///
/// A pair given more than once is locked once in its class, so an append that
/// locks its push's increments with its sender's reset in one acquisition
/// never waits on its own guard.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn lock_counter_classes<Pairs, Highlights>(
	&self,
	pairs: Pairs,
	highlights: Highlights,
) -> Counters
where
	Pairs: IntoIterator<Item = Key>,
	Highlights: IntoIterator<Item = Key>,
{
	let (notifications, highlights) = (sorted_keys(pairs), sorted_keys(highlights));
	let notification_guards = lock_each(&self.notification_increment_mutex, &notifications).await;
	let highlight_guards = lock_each(&self.highlight_increment_mutex, &highlights).await;

	Counters {
		notifications,
		highlights,
		_notification_guards: notification_guards,
		_highlight_guards: highlight_guards,
	}
}

/// Whether this acquisition holds the notification counter lock of `user_id`
/// in `room_id`.
///
/// A staging helper asserts it for the pair it writes, so a caller that locked
/// another pair fails in a debug build.
#[implement(Counters)]
#[must_use]
pub fn covers(&self, room_id: &RoomId, user_id: &UserId) -> bool {
	holds(&self.notifications, room_id, user_id)
}

/// Whether this acquisition holds the highlight counter lock of `user_id` in
/// `room_id`.
///
/// Staging asserts it before incrementing a highlight counter.
#[implement(Counters)]
#[must_use]
pub fn covers_highlight(&self, room_id: &RoomId, user_id: &UserId) -> bool {
	holds(&self.highlights, room_id, user_id)
}

fn holds(keys: &[Key], room_id: &RoomId, user_id: &UserId) -> bool {
	keys.binary_search_by(|(room, user)| (room.as_ref(), user.as_ref()).cmp(&(room_id, user_id)))
		.is_ok()
}

fn sorted_keys<Pairs>(pairs: Pairs) -> Keys
where
	Pairs: IntoIterator<Item = Key>,
{
	let mut keys: Keys = pairs.into_iter().collect();

	keys.sort_unstable();
	keys.dedup();
	keys
}

async fn lock_each(mutex: &CountMutex, keys: &[Key]) -> Guards {
	keys.iter()
		.stream()
		.then(|key| mutex.lock(key))
		.collect()
		.await
}

/// Encodes the key of a pair's counter: its thread's when `thread_root` names
/// one, else the room's.
pub(super) fn counter_key(
	user: &UserId,
	room_id: &RoomId,
	thread_root: Option<&EventId>,
) -> KeyBuf {
	match thread_root {
		| None => serialize_key((user, room_id)),
		| Some(root) => serialize_key((user, room_id, root)),
	}
	.expect("a counter key")
}

/// Decodes a counter as read, zero when absent or unreadable.
pub(super) fn counted_value(count: Result<Handle<'_>>) -> u64 {
	count.deserialized().unwrap_or(0)
}
