//! Ends the process at an event's write, and reads back what a room shows.
//!
//! A crash test arms an exit on every core row of the event it interrupts, then
//! runs the event's path. The first notification of any of those rows ends the
//! process, so the restart finds what that one write made durable: every row
//! when they commit together, and only the first write's rows when one is
//! split off. A later phase reopens the database and compares the crashed
//! room's [`View`] with a room laid down from the same template.

use std::{
	collections::BTreeMap,
	process::exit,
	sync::Arc,
	task::{Wake, Waker},
};

use futures::{StreamExt, TryStreamExt};
use ruma::{EventId, OwnedUserId, RoomId, events::TimelineEventType};
use tuwunel_core::{Result, implement, smallvec::SmallVec};
use tuwunel_database::{Engine, SEP};
use tuwunel_matrix::{PduCount, StateKey};

use super::watch::armed_watcher;
use crate::{
	Services,
	rooms::{obligations::key::decode, short::ShortStateKey},
};

/// A room's leaf positions: usually one, more where its timeline forks.
type Leaves = SmallVec<[Option<usize>; 1]>;

/// Where a crash at a write leaves the write.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Crash {
	/// Not durable: the process ends with the write in the WAL's buffer, which
	/// the append's cork holds unflushed.
	Before,

	/// Durable: the WAL flushes first, keeping the write and every earlier one.
	After,
}

/// Ends the process as its crash names when a watched row wakes it.
struct Exit {
	engine: Arc<Engine>,
	crash: Crash,
}

/// What a room shows its readers, each event named by its timeline position.
///
/// Rooms laid down from one template under different IDs show equal views when
/// their timelines, frontiers, state, members, references and records match.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct View {
	/// Each accepted event's type and state key, in timeline order.
	timeline: Vec<(TimelineEventType, Option<StateKey>)>,

	/// The forward extremities' positions, sorted; `None` for one off the
	/// timeline.
	leaves: Leaves,

	/// The position of each current state event, by its short state key.
	state: BTreeMap<ShortStateKey, Option<usize>>,

	/// The members indexed as joined, in key order.
	joined: Vec<OwnedUserId>,

	/// The room's joined count.
	joined_count: u64,

	/// The positions of the events the room's later events cite, sorted;
	/// `None` for one off the timeline.
	references: Vec<Option<usize>>,

	/// Each outstanding record's event position and effect tag, in key order.
	records: Vec<(Option<usize>, u8)>,
}

/// Runs `write` with an exit armed on each of `rows`, ending the process as
/// `crash` names at the first notification of any of them.
///
/// Every watcher is armed before `write` is first polled and stays armed while
/// it runs, so no write of the event escapes them.
///
/// # Panics
///
/// When `write` returns without notifying a row.
pub(crate) async fn crash_at_write<Key, Write>(
	services: &Services,
	rows: &[(&str, Key)],
	crash: Crash,
	write: Write,
) -> Result
where
	Key: AsRef<[u8]> + Sync,
	Write: Future<Output = Result> + Send,
{
	let engine = services.db.engine.clone();
	let exit = Waker::from(Arc::new(Exit { engine, crash }));
	let armed: Vec<_> = rows
		.iter()
		.map(|(map, key)| {
			// pinned across the move into armed
			let watcher = Box::pin(services.db[*map].watch_raw_prefix_once(key));

			armed_watcher(watcher, &exit)
		})
		.collect();

	write.await?;

	panic!("none of the {} armed rows notified", armed.len());
}

impl Wake for Exit {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) { self.crash.kill(&self.engine) }
}

/// Ends the process as this crash, running no destructor, after flushing the
/// WAL for a crash after the write.
///
/// The process ends as a crash would, so no cork's drop flushes the WAL for it.
#[implement(Crash)]
pub(crate) fn kill(self, engine: &Engine) -> ! {
	if matches!(self, Self::After) {
		engine.flush().expect("the WAL flushes");
	}

	exit(0)
}

/// Reads what `room` shows its readers.
///
/// Its events are named by their timeline positions, so a caller can compare
/// rooms whose event IDs differ.
///
/// # Errors
///
/// When the room's timeline, current state, members or records cannot be
/// read.
pub(crate) async fn view(services: &Services, room: &RoomId) -> Result<View> {
	let (events, timeline): (Vec<_>, Vec<_>) = services
		.timeline
		.pdus(None, room, None)
		.map_ok(|(count, pdu)| ((count, pdu.event_id), (pdu.kind, pdu.state_key)))
		.try_collect()
		.await?;

	let position_by_id = |id: &EventId| events.iter().position(|(_, at)| at == id);
	let position_by_bytes = |bytes: &[u8]| {
		events
			.iter()
			.position(|(_, at)| at.as_bytes() == bytes)
	};

	let position_by_count = |count: PduCount| events.iter().position(|(at, _)| *at == count);
	let leaves = services
		.state
		.get_forward_extremities(room)
		.map(position_by_id)
		.collect()
		.await;

	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let state = services
		.state_accessor
		.state_full_ids_strict(shortstatehash)
		.map_ok(|(key, id)| (key, position_by_id(&id)))
		.try_collect()
		.await?;

	let joined = services
		.state_cache
		.room_members_checked(room)
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	let joined_count = services
		.state_cache
		.room_joined_count(room)
		.await?;

	let in_room = [room.as_bytes(), &[SEP]].concat();
	let references = services.db["referencedevents"]
		.raw_keys_prefix(&in_room)
		.map_ok(|key| {
			key.strip_prefix(in_room.as_slice())
				.and_then(position_by_bytes)
		})
		.try_collect()
		.await?;

	let shortroomid = services.short.get_shortroomid(room).await?;
	let records = services.db["roomeffectpdu_obligation"]
		.raw_keys_prefix(&shortroomid.to_be_bytes())
		.map_ok(decode)
		.map_ok(|(lane, pdu_id)| (position_by_count(pdu_id.pdu_count()), lane.tag))
		.try_collect()
		.await?;

	Ok(View {
		timeline,
		leaves: sorted(leaves),
		state,
		joined,
		joined_count,
		references: sorted(references),
		records,
	})
}

fn sorted<Positions>(mut positions: Positions) -> Positions
where
	Positions: AsMut<[Option<usize>]>,
{
	positions.as_mut().sort_unstable();
	positions
}
