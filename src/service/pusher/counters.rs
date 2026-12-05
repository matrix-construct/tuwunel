use futures::StreamExt;
use ruma::{OwnedRoomId, OwnedUserId, RoomId, UserId};
use tuwunel_core::{
	implement,
	smallvec::SmallVec,
	utils::{IterStream, MutexMapGuard},
};

use super::CountMutex;

/// The pair one counter lock is keyed by.
type Key = (OwnedRoomId, OwnedUserId);

/// The pairs of one acquisition, sorted and deduplicated; usually one.
type Keys = SmallVec<[Key; 1]>;

/// The guards over the pairs of one acquisition.
type Guards = SmallVec<[MutexMapGuard<Key, ()>; 1]>;

/// The notification counter lock of every `(room, user)` pair a write touches,
/// held until dropped.
///
/// The notification counter's read-modify-writes and resets serialize on a
/// lock per pair, so the staging helpers take this as proof the write holds
/// it. A write acquires its pairs once, in key order, so overlapping
/// acquisitions never deadlock and a staged write never waits on its own guard.
/// The highlight counter's reset takes no lock, as before.
pub struct Counters {
	keys: Keys,
	_notifications: Guards,
}

/// Acquires the notification counter lock of every pair, in key order.
///
/// A pair given more than once is locked once.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn lock_counters<Pairs>(&self, pairs: Pairs) -> Counters
where
	Pairs: IntoIterator<Item = Key>,
{
	let keys = sorted_keys(pairs);
	let notifications = lock_each(&self.notification_increment_mutex, &keys).await;

	Counters { keys, _notifications: notifications }
}

impl Counters {
	/// Whether this acquisition holds the notification counter lock of
	/// `user_id` in `room_id`.
	///
	/// A staging helper asserts it for the pair it writes, so a caller that
	/// locked another pair fails in a debug build.
	#[must_use]
	pub fn covers(&self, room_id: &RoomId, user_id: &UserId) -> bool {
		self.keys
			.iter()
			.any(|(room, user)| room == room_id && user == user_id)
	}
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
