//! Probes on the rows one write is meant to commit together.
//!
//! A test arms a probe on each row, then runs the write. Each probe runs the
//! test's predicate at its row's first write notification, so a predicate that
//! tells the write's new state from the old catches a row committed in a write
//! of its own, before or after the others.

use std::{
	fmt::Debug,
	pin::Pin,
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
};

use ruma::{RoomId, UserId};
use serde::Serialize;
use tuwunel_core::{Result, utils::u64_from_bytes};
use tuwunel_database::{keyval::KeyBuf, serialize_key};

use super::poll_once;
use crate::Services;

/// A row a probe watches: its map's name and its key.
///
/// The key is serialized, and the probe wakes on a write to any key it
/// prefixes.
pub(crate) type Row = (&'static str, KeyBuf);

/// What each probe saw, by row: `None` when its row never notified.
///
/// The observations follow the order of the rows given.
pub(crate) type Observations = Vec<Option<bool>>;

/// Records the predicate's result when the watched row first wakes the probe.
///
/// The predicate runs while the notifying write is the newest, so a row a
/// later write adds is not readable to it.
struct Probe<Predicate> {
	services: Arc<Services>,
	predicate: Predicate,
	readable: OnceLock<bool>,
}

impl<Predicate> Wake for Probe<Predicate>
where
	Predicate: Fn(&Services) -> bool + Send + Sync + 'static,
{
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let readable = (self.predicate)(&self.services);

		self.readable.set(readable).ok();
	}
}

/// Runs `write` while a probe watches each of `rows`, and returns what each
/// probe saw.
///
/// Every probe runs `predicate` at its row's first notification and records
/// the result. `None` means the row never notified. The write's error
/// propagates.
pub(crate) async fn one_write<Write, Predicate>(
	services: &Arc<Services>,
	rows: &[Row],
	write: Write,
	predicate: Predicate,
) -> Result<Observations>
where
	Write: Future<Output = Result>,
	Predicate: Fn(&Services) -> bool + Clone + Send + Sync + 'static,
{
	let armed: Vec<_> = rows
		.iter()
		.map(|(map, key)| {
			let probe = Arc::new(Probe {
				services: services.clone(),
				predicate: predicate.clone(),
				readable: OnceLock::new(),
			});

			// pinned across the move into armed
			let watcher = Box::pin(services.db[*map].watch_raw_prefix_once(key));
			let watcher = armed_watcher(watcher, &Waker::from(probe.clone()));

			(probe, watcher)
		})
		.collect();

	write.await?;

	let seen = armed
		.into_iter()
		.map(|(probe, _watcher)| probe.readable.get().copied())
		.collect();

	Ok(seen)
}

/// Polls a watcher once, so it wakes the probe behind `waker` at the next write
/// to its rows.
///
/// The first poll must be pending: a watcher ready before the write cannot
/// show that the write woke it.
pub(super) fn armed_watcher<Watcher: Future>(
	mut watcher: Pin<Box<Watcher>>,
	waker: &Waker,
) -> Pin<Box<Watcher>> {
	assert!(poll_once(watcher.as_mut(), waker).is_pending(), "the watcher is armed");
	watcher
}

/// Checks whether `map` holds a row under `key`.
///
/// A key that does not serialize, or a failed lookup, reads as no row.
pub(crate) fn readable<Key>(services: &Services, map: &str, key: Key) -> bool
where
	Key: Serialize + Debug,
{
	serialize_key(key).is_ok_and(|key| services.db[map].get_blocking(&key).is_ok())
}

/// Reads one of a room's aggregate membership counts.
///
/// A missing row and a count that does not decode both read as `None`.
pub(crate) fn aggregate_count(services: &Services, map: &str, room_id: &RoomId) -> Option<u64> {
	services.db[map]
		.get_blocking(room_id.as_bytes())
		.ok()
		.and_then(|count| u64_from_bytes(&count).ok())
}

/// Reads a member's joined position in a room without awaiting, as a write's
/// probe must.
///
/// A member not joined and a position that does not decode both read as
/// `None`.
pub(crate) fn joined_position(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
) -> Option<u64> {
	serialize_key((room_id, user_id))
		.ok()
		.and_then(|key| {
			services.db["roomuserid_joined"]
				.get_blocking(&key)
				.ok()
		})
		.and_then(|count| u64_from_bytes(&count).ok())
}
