//! Deferred push suppression queues.
//!
//! Stores suppressed push events in memory until they can be flushed. This is
//! intentionally in-memory only: suppressed events are discarded on restart.

use std::{
	collections::{HashMap, VecDeque},
	sync::{Mutex, MutexGuard},
};

use ruma::{OwnedRoomId, OwnedUserId, RoomId, UserId};
use tuwunel_core::{
	debug, implement, trace,
	utils::{self, MutexExt},
};
use tuwunel_matrix::pdu::{PduCount, RawPduId};

const SUPPRESSED_MAX_EVENTS_PER_ROOM: usize = 512;
const SUPPRESSED_MAX_EVENTS_PER_PUSHKEY: usize = 4096;
const SUPPRESSED_MAX_ROOMS_PER_PUSHKEY: usize = 256;

/// The PDUs suppressed for one pusher, grouped by room.
///
/// The PDUs of one room are listed in the order they were withheld in and the
/// rooms themselves are unordered; the flush admits a room's PDUs in that
/// order but sends a few at a time, so delivery order is not promised.
pub type SuppressedRooms = Vec<(OwnedRoomId, Vec<RawPduId>)>;

/// The suppressed PDUs of every pusher a user owns, keyed by pushkey.
///
/// This is the shape a whole-user flush drains.
pub type SuppressedPushes = Vec<(String, SuppressedRooms)>;

type Queues = HashMap<OwnedUserId, HashMap<String, PushkeyQueue>>;

#[derive(Default)]
pub(super) struct SuppressedQueue {
	inner: Mutex<Queues>,
}

#[derive(Default)]
struct PushkeyQueue {
	rooms: HashMap<OwnedRoomId, VecDeque<SuppressedEvent>>,
	total_events: usize,
}

#[derive(Clone, Debug)]
struct SuppressedEvent {
	pdu_id: RawPduId,
	_inserted_at_ms: u64,
}

impl SuppressedQueue {
	fn drain_room(queue: VecDeque<SuppressedEvent>) -> Vec<RawPduId> {
		queue
			.into_iter()
			.map(|event| event.pdu_id)
			.collect()
	}

	fn drop_one_front(queue: &mut VecDeque<SuppressedEvent>, total_events: &mut usize) -> bool {
		if queue.pop_front().is_some() {
			*total_events = total_events.saturating_sub(1);
			return true;
		}

		false
	}
}

/// Enqueue a PDU for later push delivery when suppression is active.
#[implement(super::Service)]
pub fn queue_suppressed_push(
	&self,
	user_id: &UserId,
	pushkey: &str,
	room_id: &RoomId,
	pdu_id: RawPduId,
) -> bool {
	let mut inner = self.suppressed.lock();
	let user_entry = inner.entry(user_id.to_owned()).or_default();
	let push_entry = user_entry.entry(pushkey.to_owned()).or_default();

	if !push_entry.rooms.contains_key(room_id)
		&& push_entry.rooms.len() >= SUPPRESSED_MAX_ROOMS_PER_PUSHKEY
	{
		debug!(
			?user_id,
			?room_id,
			pushkey,
			max_rooms = SUPPRESSED_MAX_ROOMS_PER_PUSHKEY,
			"Suppressed push queue full (rooms); dropping event"
		);
		return false;
	}

	let queue = push_entry
		.rooms
		.entry(room_id.to_owned())
		.or_default();

	if queue
		.back()
		.is_some_and(|event| event.pdu_id == pdu_id)
	{
		trace!(?user_id, ?room_id, pushkey, "Suppressed push event is duplicate; skipping");
		return false;
	}

	if push_entry.total_events >= SUPPRESSED_MAX_EVENTS_PER_PUSHKEY && queue.is_empty() {
		debug!(
			?user_id,
			?room_id,
			pushkey,
			max_events = SUPPRESSED_MAX_EVENTS_PER_PUSHKEY,
			"Suppressed push queue full (total); dropping event"
		);
		return false;
	}

	while queue.len() >= SUPPRESSED_MAX_EVENTS_PER_ROOM
		|| push_entry.total_events >= SUPPRESSED_MAX_EVENTS_PER_PUSHKEY
	{
		if !SuppressedQueue::drop_one_front(queue, &mut push_entry.total_events) {
			break;
		}
	}

	queue.push_back(SuppressedEvent {
		pdu_id,
		_inserted_at_ms: utils::millis_since_unix_epoch(),
	});
	push_entry.total_events = push_entry.total_events.saturating_add(1);

	true
}

/// Take the queue lock, adopting a poisoned one.
///
/// Every write moves a pushkey's total in step with its queues, so a poisoned
/// lock still guards totals that match. The queues are only a best-effort
/// buffer that a restart discards.
#[implement(SuppressedQueue)]
#[inline]
fn lock(&self) -> MutexGuard<'_, Queues> { self.inner.lock_adopting() }

/// Take and remove all suppressed PDUs for a given user + pushkey.
#[implement(super::Service)]
pub fn take_suppressed_for_pushkey(&self, user_id: &UserId, pushkey: &str) -> SuppressedRooms {
	let mut inner = self.suppressed.lock();
	let Some(user_entry) = inner.get_mut(user_id) else {
		return Vec::new();
	};

	let Some(push_entry) = user_entry.remove(pushkey) else {
		return Vec::new();
	};

	if user_entry.is_empty() {
		inner.remove(user_id);
	}

	push_entry
		.rooms
		.into_iter()
		.map(|(room_id, queue)| (room_id, SuppressedQueue::drain_room(queue)))
		.collect()
}

/// Take and remove all suppressed PDUs for a given user across all pushkeys.
#[implement(super::Service)]
pub fn take_suppressed_for_user(&self, user_id: &UserId) -> SuppressedPushes {
	let mut inner = self.suppressed.lock();
	let Some(user_entry) = inner.remove(user_id) else {
		return Vec::new();
	};

	user_entry
		.into_iter()
		.map(|(pushkey, queue)| {
			let rooms = queue
				.rooms
				.into_iter()
				.map(|(room_id, q)| (room_id, SuppressedQueue::drain_room(q)))
				.collect();
			(pushkey, rooms)
		})
		.collect()
}

/// Clear a room's suppressed PDUs older than `before`, across all pushkeys.
///
/// A PDU at or past the bound stays queued, so a reset clears only what it
/// covers.
#[implement(super::Service)]
pub fn clear_suppressed_room(
	&self,
	user_id: &UserId,
	room_id: &RoomId,
	before: PduCount,
) -> usize {
	let mut inner = self.suppressed.lock();
	let Some(user_entry) = inner.get_mut(user_id) else {
		return 0;
	};

	let removed = clear_rooms_before(user_entry, room_id, before);

	if user_entry.is_empty() {
		inner.remove(user_id);
	}

	removed
}

/// Clears the room's PDUs older than `before` from every pushkey.
///
/// A pushkey left with no room is pruned, and the count returned is of the
/// PDUs removed.
fn clear_rooms_before(
	pushkeys: &mut HashMap<String, PushkeyQueue>,
	room_id: &RoomId,
	before: PduCount,
) -> usize {
	let mut removed: usize = 0;

	pushkeys.retain(|_, push_entry| {
		removed = removed.saturating_add(push_entry.clear_room_before(room_id, before));
		!push_entry.rooms.is_empty()
	});

	removed
}

impl PushkeyQueue {
	/// The pushkey-wide total drops with the room's queue, since it caps every
	/// room's queue for the pushkey together.
	fn clear_room_before(&mut self, room_id: &RoomId, before: PduCount) -> usize {
		let Some(queue) = self.rooms.get_mut(room_id) else {
			return 0;
		};

		let held = queue.len();

		queue.retain(|event| event.pdu_id.pdu_count() >= before);

		let removed = held.saturating_sub(queue.len());

		if queue.is_empty() {
			self.rooms.remove(room_id);
		}

		self.total_events = self.total_events.saturating_sub(removed);
		removed
	}
}

/// Clear suppressed PDUs for a specific pushkey.
#[implement(super::Service)]
pub fn clear_suppressed_pushkey(&self, user_id: &UserId, pushkey: &str) -> usize {
	let mut inner = self.suppressed.lock();
	let Some(user_entry) = inner.get_mut(user_id) else {
		return 0;
	};

	let removed = user_entry
		.remove(pushkey)
		.map(|queue| queue.total_events)
		.unwrap_or(0);

	if user_entry.is_empty() {
		inner.remove(user_id);
	}

	removed
}

/// Snapshot the suppressed events for one pusher without draining them.
///
/// Ownership lets callers inspect the snapshot without holding the queue lock.
#[implement(super::Service)]
pub fn suppressed_for_pushkey(
	&self,
	user_id: &UserId,
	pushkey: &str,
) -> impl Iterator<Item = (OwnedRoomId, RawPduId)> + use<> {
	self.suppressed
		.lock()
		.get(user_id)
		.and_then(|user| user.get(pushkey))
		.into_iter()
		.flat_map(|queue| queue.rooms.iter())
		.flat_map(|(room, events)| {
			events
				.iter()
				.map(move |event| (room.clone(), event.pdu_id))
		})
		.collect::<Vec<_>>()
		.into_iter()
}
