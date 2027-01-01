//! Work an event leaves for after its commit, held as durable records.
//!
//! A producer stages a record in the transaction that owns the record's
//! prerequisite, and the transaction committing the effect's results deletes
//! it. A record whose effect failed waits in a map of its own, parked, so
//! neither the lanes nor a scan of them walks it. One worker runs the records,
//! woken by hints their producers send once they commit.

mod adoption;
mod appservice;
mod federation;
pub mod key;
mod locks;
mod parked;
mod runner;
mod staging;
#[cfg(test)]
mod tests;

use std::{
	fmt::Write,
	future::ready,
	pin::pin,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
	},
};

use async_trait::async_trait;
use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt, stream::try_unfold};
use loole::{Receiver, Sender, bounded};
use ruma::RoomId;
use tuwunel_core::{
	Err, Result, error, implement,
	utils::{
		BoolExt, OptionExt,
		result::NotFound,
		stream::{IterStream, automatic_width},
	},
};
use tuwunel_database::{Map, Txn};
use tuwunel_matrix::{
	Event,
	pdu::{PduEvent, RawPduId},
};

#[cfg(test)]
use self::tests::Hooks;
pub use self::{
	key::{Audience, Effect, Lane},
	staging::Staging,
};
use self::{
	key::{Key, decode, encode, lane},
	runner::Held,
};
use crate::{
	Args,
	rooms::{
		manifold::Version,
		short::{ShortRoomId, ShortStateHash},
	},
	service::make_name,
	services::OnceServices,
};

/// Holds the records of the work events leave for after their commit, and runs
/// them.
///
/// A caller stages a record in the transaction that commits the record's
/// prerequisite, so the record exists exactly when the work is owed.
pub struct Service {
	db: Data,
	services: Arc<OnceServices>,

	/// Hints of committed records for the worker, each the record's key.
	hints: (Sender<Key>, Receiver<Key>),

	/// Set when a hint found the channel full, asking the worker to rescan.
	rescan: AtomicBool,

	/// What the worker has done since it started.
	counters: Counters,

	/// Hooks a test sets on the worker's runs.
	#[cfg(test)]
	hooks: Hooks,
}

struct Data {
	roomeffectpdu_obligation: Arc<Map>,
	roomeffectpdu_parked: Arc<Map>,
}

/// Counts what the worker has done, for the memory usage report.
///
/// Every count but `lanes` grows from the worker's start; `lanes` is the table's
/// size as the worker last left it.
#[derive(Default)]
struct Counters {
	/// Records run, each with its transition committed.
	runs: AtomicU64,

	/// Records deleted because their events were gone.
	gone: AtomicU64,

	/// Failed runs, each parking its record or putting off its next retry.
	parked: AtomicU64,

	/// Retries of parked records.
	retried: AtomicU64,

	/// Lanes of a tag this build does not know, passed over by rescans.
	unknown: AtomicU64,

	/// Lanes the worker's table holds: draining, waiting or keeping a floor.
	lanes: AtomicUsize,
}

/// The effects whose outstanding records a room's deletion hands off before
/// its purge.
///
/// Room deletion finishes the federation handoff before it starts the
/// appservice handoff.
const HANDOFFS: [Effect; 2] = [Effect::Federation, Effect::Appservice];

/// Hints the channel holds; one more finds it full and asks for a rescan.
const HINTS: usize = 4096;

#[async_trait]
impl crate::Service for Service {
	fn build(args: &Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				roomeffectpdu_obligation: args.db["roomeffectpdu_obligation"].clone(),
				roomeffectpdu_parked: args.db["roomeffectpdu_parked"].clone(),
			},
			services: args.services.clone(),
			hints: bounded(HINTS),
			rescan: AtomicBool::new(false),
			counters: Counters::default(),
			#[cfg(test)]
			hooks: Hooks::default(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		if self.services.db.is_read_only() {
			return Ok(()); // Running a record deletes it.
		}

		self.run_lanes().await;

		Ok(())
	}

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let counters = &self.counters;
		let lanes = counters.lanes.load(Ordering::Relaxed);

		writeln!(out, "- obligation_lanes: {lanes}")?;

		[
			("runs", &counters.runs),
			("gone", &counters.gone),
			("parked", &counters.parked),
			("retried", &counters.retried),
			("unknown_lanes", &counters.unknown),
		]
		.into_iter()
		.try_for_each(|(name, count)| {
			writeln!(out, "- obligation_{name}: {}", count.load(Ordering::Relaxed))
		})?;

		Ok(())
	}

	async fn interrupt(&self) {
		let (sender, _) = &self.hints;

		if !sender.is_closed() {
			sender.close();
		}
	}

	fn name(&self) -> &str { make_name(module_path!()) }
}

/// Stages the deletes of an event's records, outstanding or parked, as its
/// row is purged.
///
/// The deletes are blind. The caller holds the event's evaluation lock, which
/// a runner holds from its recheck through its commit, so a runner either
/// committed first or finds its record gone. Only effects this build knows are
/// deleted, since each blind delete leaves a tombstone in its lane; a record of
/// any other tag waits for the room's deletion.
#[implement(Service)]
pub fn purge(&self, txn: &mut Txn, pdu_id: &RawPduId) {
	Effect::ALL
		.iter()
		.map(|&effect| encode(pdu_id, effect.into()))
		.for_each(|key| {
			txn.del_raw(&self.db.roomeffectpdu_obligation, &key);
			txn.del_raw(&self.db.roomeffectpdu_parked, &key);
		});
}

/// Deletes a room's records, outstanding or parked, as the room is purged.
///
/// It runs before the rest of the purge, under the room's state lock, which
/// every producer of a record holds. The room's outstanding federation and
/// appservice records are handed off first, so their events' queue rows exist
/// as the purge begins. Each record then goes under its event's evaluation lock, so a
/// runner past its recheck commits first and the rest of the purge clears what
/// it wrote, while one behind it finds nothing to do. A failed read in one map
/// still lets the other be swept; the first error is returned.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn delete_room(&self, room_id: &RoomId) -> Result {
	let shortroomid = self
		.services
		.short
		.get_shortroomid(room_id)
		.await
		.present()?;

	let Some(shortroomid) = shortroomid else {
		return Ok(());
	};

	HANDOFFS
		.into_iter()
		.stream()
		.for_each(|effect| self.hand_off(shortroomid, effect))
		.await;

	let prefix = shortroomid.to_be_bytes();
	let outstanding = self
		.sweep(&self.db.roomeffectpdu_obligation, &prefix)
		.await;

	let parked = self
		.sweep(&self.db.roomeffectpdu_parked, &prefix)
		.await;

	outstanding.and(parked)
}

/// Runs a room's outstanding records of a handoff `effect` ahead of its purge,
/// as the runner would, each under its event's lock after its recheck.
///
/// The room's final events get their queue rows before the purge begins, the
/// last leave among them when it was made here rather than through another
/// server; a sender reaching a row after the purge deleted its event drops
/// it. Every producer has finished under the state lock the
/// caller holds, so each record's count has retired. A run that fails parks
/// its record, as an appservice one does before the registry has loaded, and
/// a failed read ends the handoff; the sweep that follows deletes what is left
/// either way.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn hand_off(&self, shortroomid: ShortRoomId, effect: Effect) {
	let lane = Lane { shortroomid, tag: effect.into() };

	self.db
		.roomeffectpdu_obligation
		.raw_keys_prefix(&lane.prefix())
		.map_ok(|key| key.iter().copied().collect())
		.try_for_each(async |key: Key| {
			let (_, pdu_id) = decode(&key);

			self.try_run(Held::Outstanding, effect, &pdu_id, &key)
				.map_ok(drop)
				.await
		})
		.inspect_err(
			|error| error!(?effect, %error, "Handing off a deleted room's events failed."),
		)
		.await
		.ok();
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn sweep(&self, map: &Arc<Map>, prefix: &[u8]) -> Result {
	map.raw_keys_prefix(prefix)
		.map_ok(|key| key.iter().copied().collect::<Key>())
		.try_for_each_concurrent(automatic_width(), async |key| {
			self.delete_record(map, &key).await
		})
		.await
}

/// Deletes one record under its event's evaluation lock.
///
/// A runner holds that lock from its recheck through its commit, so one past
/// its recheck commits before the record goes. A record no runner can hold is
/// deleted blind.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn delete_record(&self, map: &Map, key: &[u8]) -> Result {
	let pdu = self.held_event(key).await?;
	let _event = pdu
		.as_ref()
		.map(Event::event_id)
		.map_async(|event_id| self.services.timeline.mutex_event.lock(event_id))
		.await;

	map.remove(key);

	Ok(())
}

/// Finds the event whose runner may hold a record.
///
/// None for a record whose tag this build does not know, which is never
/// decoded and which no runner here runs, or whose event's row is already gone,
/// since no runner can be past its recheck then.
#[implement(Service)]
async fn held_event(&self, key: &[u8]) -> Result<Option<PduEvent>> {
	if lane(key).effect().is_none() {
		return Ok(None);
	}

	let (_, pdu_id) = decode(key);

	self.event(&pdu_id).await
}

#[implement(Service)]
async fn event(&self, pdu_id: &RawPduId) -> Result<Option<PduEvent>> {
	self.services
		.timeline
		.get_pdu_from_id(pdu_id)
		.await
		.present()
}

/// The version of the state a record names, when its room has moved on from it
/// since.
///
/// It is read after the current-state read it vouches for. Every write of a
/// room's state moves the room's pointer, which only rises, so a pointer still
/// at the record's state means that no such write committed between the record
/// and that read. It cannot tell of a membership index that had already fallen
/// behind the state, as every reader of the index finds it. A room without a
/// pointer was purged since, as only a purge deletes one, so its record reads the
/// room as it is now.
///
/// # Errors
///
/// A failed read, or a state of another room.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn moved_from(
	&self,
	room_id: &RoomId,
	named: Option<ShortStateHash>,
) -> Result<Option<Version>> {
	let Some(named) = named else {
		return Ok(None);
	};

	let pointer = self.services.manifold.pointer(room_id).await?;

	pointer
		.is_some_and(|pointer| pointer != named)
		.then_async(|| self.named_state(room_id, named))
		.await
		.transpose()
}

/// Resolves the state a record names, which must be one of its event's room.
///
/// The event goes to the members of that state, so another room's is refused.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn named_state(&self, room_id: &RoomId, named: ShortStateHash) -> Result<Version> {
	let version = self.services.state_accessor.route(named).await?;

	if version.room_id != room_id {
		return Err!(Database("State {named} is of another room than {room_id}."));
	}

	Ok(version)
}

/// Streams every lane holding an outstanding record, in key order.
///
/// It seeks past each lane instead of reading its records, so a long lane
/// costs one seek, and parked records are never visited. A lane whose tag this
/// build does not know is passed over.
#[implement(Service)]
pub fn lanes(&self) -> impl Stream<Item = Result<Lane>> + Send + '_ {
	try_unfold(Some(Lane::default().prefix()), async |from| {
		let Some(from) = from else {
			return Ok(None);
		};

		let lane = self.first_lane(&from).await?;

		Ok(lane.map(|lane| (lane, lane.successor())))
	})
	.try_filter(|lane| ready(lane.effect().is_some()))
}

/// The lane of the first outstanding record at or after `from`.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn first_lane(&self, from: &[u8]) -> Result<Option<Lane>> {
	#[cfg(test)]
	self.hooks.read()?;

	let keys = self
		.db
		.roomeffectpdu_obligation
		.raw_keys_from(from);

	#[cfg(test)]
	let keys = keys.inspect_ok(|_| self.hooks.visit());

	let lanes = keys.map_ok(lane);

	pin!(lanes).try_next().await
}
