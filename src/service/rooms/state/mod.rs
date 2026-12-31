//! Changes room state and tracks each room's forward extremities.
//!
//! The service associates events with the states before and after them and
//! replays derived cache effects when state is forced. A new state is a version
//! the manifold service prepares and stages, in the write of the event or the
//! command that brings it.

pub mod event_row;
mod fetch_state;
mod joined;
mod prune;
mod replay;
#[cfg(test)]
mod tests;

use std::{fmt::Write, iter::once, pin::pin, sync::Arc};

use async_trait::async_trait;
/// Fetches state events through a held map, by type and state key.
///
/// Sibling services use it to tell absent state from missing storage.
pub(crate) use fetch_state::HeldState;
use futures::{FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt, future::join_all};
/// A remote join's own state, prepared and staged by this service.
///
/// The join's append carries it to the join's write.
pub(crate) use joined::JoinedState;
/// Re-exports the receive-path pruning goal calculation within the crate.
///
/// Sibling room services use it to pace extremity reduction.
pub(crate) use prune::prune_goal;
/// Re-exports the forward-extremity pruning result and invocation source.
///
/// Callers use these types to report pruning effects and select path-specific
/// behavior.
pub use prune::{PruneSummary, Trigger};
/// Membership replay for a forced state.
///
/// The federation path prepares a replay with the room's next state and stages
/// it in the accepted event's write.
pub(crate) use replay::{Events, Joins, Replay, StagedReplay};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, RoomId, RoomVersionId, UserId,
	events::{AnyStrippedStateEvent, StateEventType, TimelineEventType},
	room_version_rules::AuthorizationRules,
	serde::Raw,
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Err, Error, Result,
	arrayvec::ArrayVec,
	boxed, debug, err, implement,
	result::{AndThenRef, FlatOk, NotFound},
	smallvec::SmallVec,
	trace,
	utils::{
		IterStream, MutexMap, MutexMapGuard, OptionExt, ReadyExt, TryFutureExtExt, TryReadyExt,
		calculate_hash,
		hash::sha256::Digest,
		result::LogErr,
		stream::{TryBroadbandExt, TryIgnore, TryTools, WidebandExt, automatic_width},
	},
	warn,
};
use tuwunel_database::{Deserialized, Ignore, Interfix, Map, Txn};
use tuwunel_matrix::{
	Event, PduEvent, RoomVersionRules, StateKey, TypeStateKey,
	pdu::MAX_AUTH_EVENTS,
	room::state::resolution::{StateMap, auth_types_for_event},
	room_version::{self, CreateContent},
};

use self::event_row::State;
#[cfg(test)]
use crate::test_utils::Fault;
use crate::{
	globals::Permit,
	integrity::undecodable,
	rooms::{
		manifold::Prepared,
		short::{ShortEventId, ShortStateHash},
		state_accessor::Resolved,
		state_compressor::{CompressedState, Delta, ShortStateInfo},
		timeline::Mapped,
	},
	services::OnceServices,
};

/// Manages current room state, the states around each event, and forward
/// extremities.
///
/// State mutations are serialized per room. The service also coordinates cache
/// updates that follow forced state changes.
pub struct Service {
	/// Serializes room state as the middle per-room operation.
	///
	/// Acquire it after the room's federation mutex and before an event's
	/// evaluation mutex or the room's timeline insertion mutex, never the other
	/// way round. A client message send acquires it after the room's send
	/// mutex.
	pub mutex: RoomMutexMap,
	services: Arc<OnceServices>,
	db: Data,

	/// Fails the scan of the forward extremities a replacement deletes.
	#[cfg(test)]
	pub(crate) leaf_scan: Fault,
}

struct Data {
	shorteventid_shortstatehash: Arc<Map>,
	roomid_shortstatehash: Arc<Map>,
	roomid_pduleaves: Arc<Map>,

	/// Each room's version, stored by the first read of its create event.
	roomid_version: Arc<Map>,
}

type RoomMutexMap = MutexMap<OwnedRoomId, ()>;
/// Guard proving exclusive access to a room's state mutation path.
///
/// Acquire it after the federation guard and before the timeline insertion
/// guard when the same operation needs all three.
pub type RoomMutexGuard = MutexMapGuard<OwnedRoomId, ()>;
type ForwardExtremities = SmallVec<[OwnedEventId; 1]>;

/// Local users a forced state's replay makes leave the room or bans.
///
/// A replay usually departs nobody, and rarely more than one.
type Departed<'a> = SmallVec<[&'a UserId; 1]>;

/// The auth event keys a read finds in the room's snapshot.
///
/// An event other than a membership names at most three.
type AuthKeys = SmallVec<[TypeStateKey; 3]>;

/// The short event IDs beside [`AuthKeys`], at most an event's auth events.
type AuthShortIds = ArrayVec<ShortEventId, MAX_AUTH_EVENTS>;

/// A local event's state, prepared ahead of the event's write.
///
/// [`Service::stage_local_state`] stages it in that write, so a new state version
/// commits with the event, and so does the event's association with the state
/// before it when it has one. A create event has none.
pub struct LocalState {
	shorteventid: ShortEventId,

	/// Whether the event is a state event, whose association, if it has one,
	/// records the state after it too.
	is_state: bool,

	/// The room's state with the event, against the state before it.
	state: Prepared,
}

/// A local event's state, staged in its write.
///
/// The caller keeps it until the event's write commits, so a new version's
/// count stays unretired until the version is visible.
pub struct StagedState {
	/// The handle of the room's state once the event's write commits.
	pub shortstatehash: ShortStateHash,

	/// A new version's count, which the caller holds until the write commits.
	pub count: Option<Permit>,
}

type SummaryCell<'a> = (&'a StateEventType, &'a str);

#[derive(Deserialize)]
struct CreateEvent {
	content: CreateContent,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			mutex: RoomMutexMap::new(),
			services: args.services.clone(),
			db: Data {
				shorteventid_shortstatehash: args.db["shorteventid_shortstatehash"].clone(),
				roomid_shortstatehash: args.db["roomid_shortstatehash"].clone(),
				roomid_pduleaves: args.db["roomid_pduleaves"].clone(),
				roomid_version: args.db["roomid_version"].clone(),
			},
			#[cfg(test)]
			leaf_scan: Fault::default(),
		}))
	}

	#[tracing::instrument(level = "debug", skip(self))]
	async fn clear_cache(&self) { self.db.roomid_version.clear_logged().await; }

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let mutex = self.mutex.len();
		writeln!(out, "- state_mutex: {mutex}")?;

		Ok(())
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Forces a room's current state to `state`, a full state.
///
/// The membership events `state` adds to the room's current state replay. They
/// commit in one write with the new state's version, the room's state pointer,
/// its rebuilt counts and the removal of its stored version. Even when the state
/// is the room's own, the write rebuilds the counts and removes the stored
/// version. After the commit the room's cached
/// appservice answers and space summary are dropped and withheld sticky events
/// are queued to be weighed again. It then attempts a badge refresh for each
/// departed local user and logs any refresh error. The caller holds the room
/// state guard throughout.
///
/// # Errors
///
/// A failed read of the room's current state, of an event's short ID, of a
/// member event among the added cells or of a member's transition inputs, or a
/// state the room's pointer refuses. Nothing of the write is committed then,
/// while a short ID and a remote member's stub created in preparing may remain.
#[implement(Service)]
// size firewall
#[boxed(debug)]
#[tracing::instrument(
	name = "force",
	level = "debug",
	skip_all,
	fields(
		count = ?self.services.globals.pending_count(),
	)
)]
pub async fn force_state<'a>(
	&'a self,
	room_id: &'a RoomId,
	state: &'a StateMap<OwnedEventId>,
	state_lock: &'a RoomMutexGuard,
) -> Result {
	let manifold = &self.services.manifold;
	let cells = self
		.services
		.short
		.get_or_create_short_state(state)
		.await?;

	let state = manifold.prepare_full(room_id, cells).await?;
	let added = state.changes().iter().try_stream();
	let events = self.replay_events(added).await?;
	let replay = self
		.prepare_replay(room_id, &events, None)
		.await?;

	let replay = self.read_replay_copies(replay, None).await;

	let txn = self.services.db.indexed_txn();
	let (txn, _, version_count) = manifold
		.stage_prepared(txn, room_id, state, state_lock)
		.await?;

	// The counts are staged below even when no member is replayed.
	let recount = false;
	let (txn, staged, replay_count) = self.stage_replay(txn, replay, recount).await;

	// The version's count is the older, and holds the other's rows back too.
	let count = version_count.or(replay_count);
	let state_cache = &self.services.state_cache;
	let txn = state_cache.stage_joined_count(txn, room_id).await;

	self.stage_version_removal(txn, room_id).execute();

	// Before any await, so a cancelled caller still drops the caches and signals.
	state_cache.forget_appservice_answers(room_id);
	self.services.spaces.cache_evict(room_id);
	self.services.sticky.state_changed(room_id);

	let departed = self
		.finish_replay(staged, Departed::new(), with_departed)
		.await;

	drop(count);

	departed
		.into_iter()
		.stream()
		.for_each_concurrent(automatic_width(), async |departed| {
			self.services
				.sending
				.refresh_push_badge(departed)
				.map(LogErr::log_err)
				.map(Result::ok)
				.await;
		})
		.await;

	Ok(())
}

/// Stages into `txn` the removal of the room's stored version.
///
/// A forced state can hold another create event, and so can the state of a
/// remote join when the one it replaces came from an old knock. A purged room can
/// come back with one. Its version may differ. In the same write as the state
/// pointer's change, no crash leaves the old version behind.
#[implement(Service)]
pub(crate) fn stage_version_removal(&self, mut txn: Txn, room_id: &RoomId) -> Txn {
	txn.del_raw(&self.db.roomid_version, room_id);
	txn
}

fn with_departed<'a>(mut departed: Departed<'a>, user_id: &'a UserId) -> Departed<'a> {
	departed.push(user_id);
	departed
}

/// Associates an event with a complete compressed state snapshot.
///
/// The snapshot hash is reused when known; otherwise a short state hash and a
/// delta from the room's current snapshot are stored together. The association
/// then commits in its own write. This records the event's state without
/// advancing the room's current state.
///
/// # Errors
///
/// A missing digest mapping or room pointer is allowed. Any other lookup error,
/// or a failure to load an existing pointer's snapshot chain, returns before
/// either the snapshot or the association is written.
#[implement(Service)]
pub async fn set_event_state(
	&self,
	event_id: &EventId,
	room_id: &RoomId,
	state_ids_compressed: Arc<CompressedState>,
) -> Result<ShortStateHash> {
	let (shorteventid, shortstatehash) = self
		.prepare_event_state(event_id, room_id, &state_ids_compressed)
		.await?;

	self.put_event_state((shorteventid, shortstatehash));

	Ok(shortstatehash)
}

/// Writes an event's association with the snapshot before it, alone.
#[implement(Service)]
pub(crate) fn put_event_state(
	&self,
	(shorteventid, shortstatehash): (ShortEventId, ShortStateHash),
) {
	const KEY_LEN: usize = size_of::<ShortEventId>();
	const VAL_LEN: usize = size_of::<ShortStateHash>();

	self.db
		.shorteventid_shortstatehash
		.aput::<KEY_LEN, VAL_LEN, _, _>(shorteventid, shortstatehash);
}

/// Prepares an event's association with a complete compressed state snapshot,
/// ahead of the write that stages it.
///
/// The event's short ID is created when absent. The snapshot hash is reused
/// when known; otherwise a short state hash and a delta from the room's current
/// snapshot are stored together. The short ID and the snapshot each commit
/// before the caller stages the event's association. Returns the event's short ID and the snapshot's short state hash.
///
/// # Errors
///
/// A missing digest mapping or room pointer is allowed. Any other lookup error,
/// or a failure to load an existing pointer's snapshot chain, returns before
/// the snapshot is written.
#[implement(Service)]
#[tracing::instrument(
	name = "prepare_event",
	level = "debug",
	skip(self, state_ids_compressed),
	fields(
		count = ?self.services.globals.pending_count(),
	)
)]
pub(crate) async fn prepare_event_state(
	&self,
	event_id: &EventId,
	room_id: &RoomId,
	state_ids_compressed: &Arc<CompressedState>,
) -> Result<(ShortEventId, ShortStateHash)> {
	let shorteventid = self
		.services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	let state_hash = calculate_hash(state_ids_compressed.iter().map(|s| &s[..]));

	if let Some(shortstatehash) = self
		.services
		.short
		.get_shortstatehash(&state_hash)
		.map(NotFound::present)
		.await?
	{
		return Ok((shorteventid, shortstatehash));
	}

	let previous_shortstatehash = self
		.get_room_shortstatehash(room_id)
		.map(NotFound::present)
		.await?;

	let states_parents = match previous_shortstatehash {
		| Some(p) =>
			self.services
				.state_compressor
				.load_shortstatehash_info(p)
				.await?,
		| None => Vec::new(),
	};

	// Only the writer creating the snapshot computes its delta.
	let delta = || {
		states_parents
			.last()
			.map(|parent_stateinfo| {
				let statediffnew: CompressedState = state_ids_compressed
					.difference(&parent_stateinfo.full_state)
					.copied()
					.collect();

				let statediffremoved: CompressedState = parent_stateinfo
					.full_state
					.difference(state_ids_compressed)
					.copied()
					.collect();

				(Arc::new(statediffnew), Arc::new(statediffremoved))
			})
			.unwrap_or_else(|| (state_ids_compressed.clone(), Arc::new(CompressedState::new())))
	};

	let shortstatehash = self
		.store_snapshot(&state_hash, &states_parents, delta)
		.await?;

	Ok((shorteventid, shortstatehash))
}

/// Stages an event's association with the snapshot before it and, when
/// recorded, the one after it.
///
/// The caller commits the returned write, so the association becomes visible
/// together with the write's other staged rows. A row with no after-state is
/// the bare 8 bytes.
#[implement(Service)]
pub(crate) fn stage_event_state(
	&self,
	mut txn: Txn,
	shorteventid: ShortEventId,
	before: ShortStateHash,
	after: Option<ShortStateHash>,
) -> Txn {
	txn.insert_raw(
		&self.db.shorteventid_shortstatehash,
		shorteventid.to_be_bytes(),
		State { before, after }.encode(),
	);

	txn
}

/// Stores a snapshot under its hash as a delta from its parents, unless known.
///
/// The delta is built only when the snapshot is new, and laid out as one no other
/// state is based on. A room state with the same content later reuses it as laid
/// out, which costs only compression: its full state is the same.
#[implement(Service)]
async fn store_snapshot(
	&self,
	state_hash: &Digest,
	parents: &[ShortStateInfo],
	delta: impl FnOnce() -> (Arc<CompressedState>, Arc<CompressedState>) + Send,
) -> Result<ShortStateHash> {
	let save_statediff = |txn: &mut Txn, shortstatehash| {
		let (added, removed) = delta();
		let delta = Delta {
			added,
			removed,
			diff_to_sibling: 1_000_000, // high number: laid out as a state no other is based on
		};

		self.services
			.state_compressor
			.save_state_from_diff(txn, shortstatehash, delta, parents)
	};

	self.services
		.short
		.get_or_create_shortstatehash(state_hash, save_statediff)
		.map_ok(|(shortstatehash, _)| shortstatehash)
		.await
}

/// Prepares a local event's state ahead of the event's write.
///
/// Only the event's short ID is written here. A state event that changes the
/// room's state gets a new version of it; any other event keeps the room's
/// state. A room may be without state only for its create event. The caller holds
/// the room's state lock until the event's write commits.
///
/// # Errors
///
/// A failed read or creation of the event's short ID, a failed read of the room's
/// state pointer or of the cell the event sets, or a room without state for an
/// event other than its create event. Nothing of the event's state is written
/// then.
#[implement(Service)]
#[tracing::instrument(name = "prepare", level = "debug", skip_all)]
pub async fn prepare_local_state(&self, pdu: &PduEvent) -> Result<LocalState> {
	let room_id = pdu.room_id();
	let shorteventid = self
		.services
		.short
		.get_or_create_shorteventid(pdu.event_id())
		.await?;

	let (kind, state_key) = (pdu.kind(), pdu.state_key());
	let state = match state_key {
		| Some(state_key) => {
			let kind: StateEventType = kind.to_cow_str().into();

			self.services
				.manifold
				.prepare_cell(room_id, &kind, state_key, shorteventid)
				.await?
		},
		| None => {
			let tail = self
				.get_room_shortstatehash(room_id)
				.map(NotFound::present)
				.await?;

			Prepared { tail, version: None }
		},
	};

	let is_state = state_key.is_some();
	let creates = is_state && *kind == TimelineEventType::RoomCreate;

	if state.tail.is_none() && !creates {
		return Err!(Database(error!(%room_id, "No room state to append a local event to.")));
	}

	Ok(LocalState { shorteventid, is_state, state })
}

/// Stages a local event's prepared state in the event's write.
///
/// When the event changes the room's state, the new version and the room's
/// pointer to it commit with the event. So does the event's association with the
/// state before it, which records the state after a state event too; a create
/// event, with no state before it, gets no association. The staged state names the
/// room's state once the write commits, and holds a new version's count unretired
/// until the caller drops it after the commit.
///
/// # Errors
///
/// A room whose state moved since the event's was prepared, or a failed read of
/// what the version is staged over; the caller drops the write.
#[implement(Service)]
pub async fn stage_local_state(
	&self,
	txn: Txn,
	room_id: &RoomId,
	LocalState { shorteventid, is_state, state }: LocalState,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, StagedState)> {
	let before = state.tail;
	let (txn, after, count) = self
		.services
		.manifold
		.stage_prepared(txn, room_id, state, state_lock)
		.await?;

	let recorded = is_state.then_some(after);
	let txn = match before {
		| Some(before) => self.stage_event_state(txn, shorteventid, before, recorded),
		| None => txn,
	};

	Ok((txn, StagedState { shortstatehash: after, count }))
}

/// The room's state before a local event, if any.
///
/// None only before a room's create event.
#[implement(LocalState)]
#[inline]
#[must_use]
pub fn before(&self) -> Option<ShortStateHash> { self.state.tail }

/// Whether a local event gives the room a new state.
///
/// False for a message, and for a state event already its key's entry.
#[implement(LocalState)]
#[inline]
#[must_use]
pub fn changes_state(&self) -> bool { self.state.version.is_some() }

/// Sets the room's current state hash without updating derived state caches.
///
/// The guard proves that the caller owns the room state mutation path. Callers
/// that change effective state must update the relevant caches separately.
#[implement(Service)]
#[tracing::instrument(skip(self, _mutex_lock), level = "debug")]
pub fn set_room_state(
	&self,
	room_id: &RoomId,
	shortstatehash: u64,
	// Take mutex guard to make sure users get the room state mutex
	_mutex_lock: &RoomMutexGuard,
) {
	const BUFSIZE: usize = size_of::<u64>();

	self.db
		.roomid_shortstatehash
		.raw_aput::<BUFSIZE, _, _>(room_id, shortstatehash);
}

/// Stages into `txn` the room's current state hash, as [`Self::set_room_state`]
/// sets it.
///
/// The pointer commits with the rest of the write, so an event and the state
/// it installs become visible together. The guard is `room_id`'s state lock,
/// held until the write commits.
#[implement(Service)]
pub fn stage_room_state(
	&self,
	mut txn: Txn,
	room_id: &RoomId,
	shortstatehash: u64,
	_mutex_lock: &RoomMutexGuard,
) -> Txn {
	txn.insert_raw(&self.db.roomid_shortstatehash, room_id, shortstatehash.to_be_bytes());
	txn
}

/// Fetches the auth events required from a room's current state.
///
/// The required state keys are derived from the proposed event and room
/// authorization rules, each read by one point lookup in the room's current
/// snapshot. A room without current state yields an empty map. A key never
/// interned, a cell absent from the state, an unmapped event or a missing PDU
/// is omitted, and any other failed read is an error; an event requiring no key
/// reads nothing past the pointer.
#[implement(Service)]
#[expect(clippy::too_many_arguments)]
#[tracing::instrument(skip(self, content), level = "debug")]
pub async fn get_auth_events(
	&self,
	room_id: &RoomId,
	kind: &TimelineEventType,
	sender: &UserId,
	state_key: Option<&str>,
	content: &serde_json::value::RawValue,
	auth_rules: &AuthorizationRules,
	include_create: bool,
) -> Result<StateMap<PduEvent>>
where
	StateEventType: Send + Sync,
	StateKey: Send + Sync,
{
	let Some(shortstatehash) = self
		.get_room_shortstatehash(room_id)
		.await
		.optional()?
	else {
		return Ok(StateMap::new());
	};

	let required =
		auth_types_for_event(kind, sender, state_key, content, auth_rules, include_create)?;

	if required.is_empty() {
		return Ok(StateMap::new());
	}

	let route = self
		.services
		.state_accessor
		.route(shortstatehash)
		.await?;

	let (state_keys, event_ids): (AuthKeys, AuthShortIds) = required
		.into_iter()
		.try_stream()
		// Serial, so later reads reuse the snapshot an earlier read loaded.
		.try_filter_map(async |key: TypeStateKey| {
			self.services
				.state_accessor
				.state_get_shortid(&route, &key.0, &key.1)
				.await
				.map(|shorteventid| (key, shorteventid))
				.optional()
		})
		.try_unzip()
		.await?;

	self.services
		.short
		.multi_get_eventid_from_short(event_ids.into_iter().stream())
		.zip(state_keys.into_iter().stream())
		.map(|(event_id, state_key)| {
			event_id
				.map(|event_id| (state_key, event_id))
				.optional()
		})
		.ready_try_filter_map(Result::Ok)
		.broad_and_then(async |(key, event_id): (TypeStateKey, OwnedEventId)| {
			self.services
				.timeline
				.get_pdu(&event_id)
				.map_ok(|pdu| (key, pdu))
				.await
				.optional()
		})
		.ready_try_filter_map(Result::Ok)
		.try_collect()
		.await
}

/// Builds stripped invite-state context for a membership event.
///
/// Recommended room state cells are fetched on a best-effort basis, then the
/// supplied membership event is appended last. A cell absent from the current
/// state is skipped, which is every cell before a room's first snapshot; any
/// other failed lookup is logged and omitted.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "debug")]
pub async fn summary_stripped<Pdu: Event>(&self, event: &Pdu) -> Vec<Raw<AnyStrippedStateEvent>> {
	let room_id = event.room_id();
	let fetches = summary_cells(event).map(|cell| self.summary_state_event(room_id, cell));

	join_all(fetches)
		.await
		.into_iter()
		.flatten()
		.map(Event::into_format)
		.chain(once(event.to_format()))
		.collect()
}

/// The room state cells a membership event's summary recommends.
///
/// The sender's member event is recommended only when the event is about
/// another user, so an invite carries its inviter's (MSC4319). A knock's
/// sender is its subject, whose earlier membership would precede the knock.
fn summary_cells<Pdu: Event>(event: &Pdu) -> impl Iterator<Item = SummaryCell<'_>> {
	let sender = event.sender().as_str();
	let inviter = event
		.state_key()
		.ne(&Some(sender))
		.then_some((&StateEventType::RoomMember, sender));

	[
		(&StateEventType::RoomCreate, ""),
		(&StateEventType::RoomJoinRules, ""),
		(&StateEventType::RoomCanonicalAlias, ""),
		(&StateEventType::RoomName, ""),
		(&StateEventType::RoomAvatar, ""),
	]
	.into_iter()
	.chain(inviter)
	.chain([(&StateEventType::RoomEncryption, ""), (&StateEventType::RoomTopic, "")])
}

/// Reads one recommended cell of the room's current state.
///
/// The cell's lookup and its event read are separate steps because both report
/// a miss the same way, and only the first of those is an absent cell.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn summary_state_event(&self, room_id: &RoomId, cell: SummaryCell<'_>) -> Option<PduEvent> {
	let (event_type, state_key) = cell;
	let event_id = self
		.services
		.state_accessor
		.room_state_get_id(room_id, event_type, state_key)
		.map(|lookup| summary_event_id(room_id, cell, lookup))
		.await?;

	self.services
		.timeline
		.get_pdu(&event_id)
		.inspect_err(unreadable_summary_event(room_id, &event_id))
		.ok()
		.await
}

fn summary_event_id(
	room_id: &RoomId,
	(event_type, state_key): SummaryCell<'_>,
	lookup: Result<OwnedEventId>,
) -> Option<OwnedEventId> {
	lookup
		.present()
		.inspect_err(|error| {
			warn!(
				%room_id,
				%event_type,
				%state_key,
				%error,
				"Omitting unreadable summary state."
			);
		})
		.flat_ok()
}

fn unreadable_summary_event(room_id: &RoomId, event_id: &EventId) -> impl Fn(&Error) {
	move |error| warn!(%room_id, %event_id, %error, "Omitting unreadable summary event.")
}

/// Builds full-PDU invite-state context for a membership event.
///
/// The room's current snapshot supplies the state, as described for
/// [`Self::summary_pdus_at`].
#[implement(Service)]
pub async fn summary_pdus<Pdu: Event>(
	&self,
	event: &Pdu,
	event_json: &CanonicalJsonObject,
	room_version: &RoomVersionId,
) -> Vec<Box<RawJsonValue>> {
	let shortstatehash = self
		.get_room_shortstatehash(event.room_id())
		.await;

	self.summary_pdus_at(event, event_json, room_version, shortstatehash)
		.await
}

/// Builds full-PDU invite-state context for a membership event from a
/// snapshot read earlier.
///
/// Recommended state from the snapshot and the supplied event are formatted for
/// the given room version as required by MSC4311. A recommended event absent
/// from the snapshot is skipped; any other failed lookup, including an
/// unreadable snapshot or an event the state references but storage cannot read
/// as a PDU, is logged and omitted. The supplied membership event is appended
/// last.
#[implement(Service)]
#[tracing::instrument(skip_all, level = "debug")]
pub async fn summary_pdus_at<Pdu: Event>(
	&self,
	event: &Pdu,
	event_json: &CanonicalJsonObject,
	room_version: &RoomVersionId,
	shortstatehash: Result<ShortStateHash>,
) -> Vec<Box<RawJsonValue>> {
	let room_id = event.room_id();
	let membership = self
		.services
		.federation
		.format_pdu_into(event_json.clone(), Some(room_version))
		.boxed() // query-depth firewall
		.await;

	// A room with a membership event to summarize has a snapshot; a failed read is a fault.
	let shortstatehash = shortstatehash
		.inspect_err(|error| {
			warn!(%room_id, %error, "Omitting summary state of an unreadable snapshot.");
		})
		.ok();

	let base = shortstatehash
		.map_async(|shortstatehash| {
			self.services
				.state_accessor
				.resolve(shortstatehash)
		})
		.await;

	base.iter()
		.cycle()
		.zip(summary_cells(event))
		.stream()
		.wide_filter_map(|(base, cell)| self.summary_state_pdu(room_id, base, cell, room_version))
		.chain(once(membership).stream())
		.collect()
		.await
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn summary_state_pdu(
	&self,
	room_id: &RoomId,
	base: &Resolved,
	cell: SummaryCell<'_>,
	room_version: &RoomVersionId,
) -> Option<Box<RawJsonValue>> {
	let (event_type, state_key) = cell;
	let event_id = self
		.services
		.state_accessor
		.state_get_id(base, event_type, state_key)
		.map(|lookup| summary_event_id(room_id, cell, lookup))
		.await?;

	// MSC4311 serves PDUs only, so the row must parse as one before it is formatted.
	self.services
		.timeline
		.get_pdu(&event_id)
		.and_then(|_| {
			self.services
				.federation
				.get_pdu_into(&event_id, Some(room_version))
		})
		.inspect_err(unreadable_summary_event(room_id, &event_id))
		.ok()
		.await
}

/// Returns the authorization and event-format rules for a room.
///
/// The rules are selected from the room version declared by its create event.
#[implement(Service)]
#[inline]
pub async fn get_room_version_rules(&self, room_id: &RoomId) -> Result<RoomVersionRules> {
	self.get_room_version(room_id)
		.await
		.and_then_ref(room_version::rules)
}

#[implement(Service)]
#[tracing::instrument(
	level = "debug"
	skip(self),
	ret(level = "trace"),
)]
/// Returns the room version declared by the room's create event.
///
/// The first read stores the version, and later reads return it without the
/// room's state. A purge, a forced state, a remote join, the short-ID repair and
/// a clearing of the caches each drop it. A first read overtaken by a purge, a
/// forced state or a remote join does not keep it. A stored version that cannot
/// be read is loaded again.
pub async fn get_room_version(&self, room_id: &RoomId) -> Result<RoomVersionId> {
	let stored = self
		.db
		.roomid_version
		.get(room_id)
		.await
		.deserialized();

	if let Ok(version) = stored {
		return Ok(version);
	}

	self.load_room_version(room_id).await
}

/// Loads the room version from the room's current state and stores it.
///
/// Transient storage errors are preserved when the version cannot be read, and
/// a failure stores nothing.
#[implement(Service)]
// cold arm
#[boxed]
#[tracing::instrument(level = "debug", skip(self))]
async fn load_room_version(&self, room_id: &RoomId) -> Result<RoomVersionId> {
	self.get_room_shortstatehash(room_id)
		.and_then(async |loaded_from| {
			let version = self.room_version_at(loaded_from).await?;

			self.store_room_version(room_id, &version, loaded_from)
				.await;

			Ok(version)
		})
		.map_err(|error| match error {
			| Error::Io(_) if !error.is_not_found() => error,
			| error => err!(Request(NotFound("No create event found: {error:?}"))),
		})
		.await
}

/// Reads the room version from the create event of a state snapshot.
///
/// Only the event's content is decoded, so a create event stored without its
/// room ID still yields the version. An unreadable accepted event falls back
/// to outlier storage, and its transient storage error is kept when that copy
/// cannot be read either.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn room_version_at(&self, shortstatehash: ShortStateHash) -> Result<RoomVersionId> {
	self.services
		.state_accessor
		.state_get_id(shortstatehash, &StateEventType::RoomCreate, "")
		.and_then(async |create_id| {
			let outlier = async |accepted: Error| {
				self.services
					.timeline
					.get_outlier(&create_id)
					.map_err(|outlier| match accepted {
						| error if error.is_transient_io() => error,
						| _ => outlier,
					})
					.await
			};

			self.services
				.timeline
				.get_non_outlier(&create_id)
				.or_else(outlier)
				.await
		})
		.map_ok(|create: CreateEvent| create.content.room_version)
		.await
}

/// Stores the version loaded from the state snapshot `loaded_from`, unless the
/// room has left that snapshot.
///
/// The load holds no lock, so a purge or a forced state can commit before the
/// version is stored, and its removal then finds no row. Each moves the room's
/// state pointer no later than it removes the row, so reading the pointer after
/// the version is stored detects the missed removal. A snapshot always names the
/// same state.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn store_room_version(
	&self,
	room_id: &RoomId,
	version: &RoomVersionId,
	loaded_from: ShortStateHash,
) {
	// A read-only engine panics on insert; the version is read again next time.
	if self.services.db.is_read_only() {
		return;
	}

	self.db
		.roomid_version
		.insert(room_id, version.as_str());

	let unmoved = self
		.get_room_shortstatehash(room_id)
		.await
		.is_ok_and(|current| current == loaded_from);

	if !unmoved {
		self.db.roomid_version.remove(room_id);
	}
}

/// Returns the room version as [`Service::get_room_version`] loads it, resolving
/// the room's state and the create event's timeline mapping untrusted.
///
/// Damage from the room's state pointer to the create event's timeline mapping is
/// `Mapped::Damaged` where that function panics, fails or reads a prefix, and the
/// state is rebuilt from storage alone. The accepted copy of the create event is
/// read before the outlier, as there. Unlike that function, only a read finding
/// no row or one that does not decode reports no create event, so any other
/// failure, a database pool failure included, is returned as itself, the accepted
/// copy's kept over the outlier's.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_version_checked(
	&self,
	room_id: &RoomId,
) -> Result<Mapped<RoomVersionId>> {
	self.services
		.state_accessor
		.room_state_get_id_checked(room_id, &StateEventType::RoomCreate, "")
		.and_then(async |create_id| match create_id {
			| Mapped::Damaged => Ok(Mapped::Damaged),
			| Mapped::Event(create_id) =>
				self.services
					.timeline
					.get_checked_keeping(&create_id, |error| !version_absent(error))
					.await,
		})
		.map_ok(|create: Mapped<CreateEvent>| create.map(|create| create.content.room_version))
		.map_err(|error| match version_absent(&error) {
			| true => err!(Request(NotFound("No create event found: {error:?}"))),
			| false => error,
		})
		.await
}

/// Whether a failed read on the way to a room's version leaves a check with no
/// version rather than with that failure.
///
/// Only a missing record or a row that does not decode does. Every other error,
/// a storage fault or a database pool failure included, is the read's own.
pub(crate) fn version_absent(error: &Error) -> bool { error.is_missing() || undecodable(error) }

#[implement(Service)]
#[tracing::instrument(
	level = "debug"
	skip(self),
	ret(level = "trace"),
)]
/// Returns the short hash of a room's current state snapshot.
///
/// The lookup reads only the current room-to-state mapping and does not
/// reconstruct the snapshot.
pub async fn get_room_shortstatehash(&self, room_id: &RoomId) -> Result<ShortStateHash> {
	self.db
		.roomid_shortstatehash
		.get(room_id)
		.await
		.deserialized()
}

/// Returns the state hash recorded for an event.
///
/// The event ID is first resolved to its short event ID before the snapshot
/// association is read.
#[implement(Service)]
pub async fn pdu_shortstatehash(&self, event_id: &EventId) -> Result<ShortStateHash> {
	self.services
		.short
		.get_shorteventid(event_id)
		.and_then(|shorteventid| self.get_shortstatehash(shorteventid))
		.await
}

#[implement(Service)]
#[tracing::instrument(
	level = "debug"
	skip(self),
	ret(level = "trace"),
)]
/// Returns the state hash recorded for a short event ID.
///
/// This is the direct lookup used after an event ID has already been shortened.
/// A row that also records the state after the event returns the state before
/// it.
pub async fn get_shortstatehash(&self, shorteventid: ShortEventId) -> Result<ShortStateHash> {
	self.get_event_state(shorteventid)
		.map_ok(|state| state.before)
		.await
}

/// Returns the states recorded for a short event ID: the one before it and,
/// when recorded, the one after it.
///
/// The row is read once and decoded in place, and a missing row stays not
/// found, so a caller can tell an event never recorded from a damaged row.
///
/// # Errors
///
/// Not found when the event has no row. A row is an error unless it is 8 bytes,
/// or 17 bytes with `0xFF` at offset 8.
#[implement(Service)]
pub fn get_event_state(
	&self,
	shorteventid: ShortEventId,
) -> impl Future<Output = Result<State>> + Send {
	const KEY_LEN: usize = size_of::<ShortEventId>();

	self.db
		.shorteventid_shortstatehash
		.aqry::<KEY_LEN, _>(&shorteventid)
		.map(|row| row.and_then_ref(|row| State::decode(row)))
}

/// Deletes a room's state pointer, its stored version and every manifold row of
/// its state, in one write.
///
/// The supplied guard is the room's state lock, so the room's state does not move
/// meanwhile. A walk's memo is written without that lock, so one that read the
/// pointer before can still store a version after; the room's next first version
/// clears it. Compressed snapshots and event associations remain stored.
///
/// # Errors
///
/// A failed scan of the manifold rows, which then stay; the pointer and the
/// stored version are deleted all the same.
#[implement(Service)]
pub(super) async fn delete_room_shortstatehash(
	&self,
	room_id: &RoomId,
	_state_lock: &RoomMutexGuard,
) -> Result {
	let db = &self.services.db;
	let (txn, cleared) = self
		.services
		.manifold
		.stage_room_clear(db.txn(), room_id)
		.inspect_ok(|(_, deleted)| debug!(%room_id, deleted, "Deleting a room's state."))
		.map_ok(|(txn, _)| (txn, Ok(())))
		.unwrap_or_else(|error| (db.txn(), Err(error)))
		.await;

	let txn = self.stage_room_state_removal(txn, room_id);

	self.stage_version_removal(txn, room_id).execute();

	cleared
}

#[implement(Service)]
fn stage_room_state_removal(&self, mut txn: Txn, room_id: &RoomId) -> Txn {
	txn.del_raw(&self.db.roomid_shortstatehash, room_id);
	txn
}

/// Collapses a room to the resolvable forward extremity latest in stream order.
///
/// Rooms with at most one leaf, or with no leaf that resolves to a timeline
/// count, are left unchanged. The return value is the number of leaves removed.
///
/// # Errors
///
/// Returns the error of a failed read of the stored leaves while replacing
/// them, with nothing written.
#[implement(Service)]
#[tracing::instrument(
	level = "debug"
	skip_all,
	fields(%room_id),
)]
pub async fn collapse_forward_extremities(
	&self,
	room_id: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result<usize> {
	let extremities: ForwardExtremities = self
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	if extremities.len() <= 1 {
		return Ok(0);
	}

	let survivor = join_all(extremities.iter().map(async |event_id| {
		self.services
			.timeline
			.get_pdu_count(event_id)
			.await
			.ok()
			.map(|count| (count, event_id))
	}))
	.await
	.into_iter()
	.flatten()
	.max_by_key(|(count, _)| *count)
	.map(|(_, event_id)| event_id);

	let Some(survivor) = survivor else {
		return Ok(0);
	};

	self.set_forward_extremities(room_id, once(&**survivor), state_lock)
		.await?;

	Ok(extremities.len().saturating_sub(1))
}

/// Reports whether a room has at least one forward extremity stored.
///
/// Only the create event can be built here without one, so a room this server
/// never held or has purged reports `false`. A failed cursor read is returned
/// as the error, never mistaken for an empty frontier.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn has_forward_extremities(&self, room_id: &RoomId) -> Result<bool> {
	let prefix = (room_id, Interfix);

	pin!(self.db.roomid_pduleaves.keys_prefix_raw(&prefix))
		.next()
		.map(|next| next.transpose().map(|key| key.is_some()))
		.await
}

#[implement(Service)]
#[tracing::instrument(
	level = "trace"
	skip(self),
)]
/// Streams the event IDs currently stored as a room's forward extremities.
///
/// Invalid rows and cursor errors are omitted. Returned references borrow the
/// database cursor and must be owned before they are retained across another
/// poll.
pub fn get_forward_extremities<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = &EventId> + Send + '_ {
	self.forward_extremities_checked(room_id)
		.ignore_err()
}

/// Streams the event IDs stored as a room's forward extremities, yielding an
/// error for each row that does not decode and each failed cursor read.
///
/// Returned references borrow the database cursor and must be owned before
/// they are retained across another poll.
#[implement(Service)]
pub(crate) fn forward_extremities_checked<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Stream<Item = Result<&EventId>> + Send + '_ {
	let prefix = (room_id, Interfix);

	self.db
		.roomid_pduleaves
		.keys_prefix(&prefix)
		.map_ok(|(_, event_id): (Ignore, &EventId)| event_id)
}

#[implement(Service)]
#[tracing::instrument(
	level = "debug"
	skip_all,
	fields(%room_id),
)]
/// Replaces all stored forward extremities for a room in one write.
///
/// The state guard keeps another frontier update from landing between the scan
/// of the old rows and the commit. A failed read of the old rows writes nothing
/// and returns its error.
pub async fn set_forward_extremities<'a, I>(
	&'a self,
	room_id: &'a RoomId,
	event_ids: I,
	state_lock: &'a RoomMutexGuard,
) -> Result
where
	I: Iterator<Item = &'a EventId> + Send + 'a,
{
	self.stage_forward_extremities(self.services.db.txn(), room_id, event_ids, state_lock)
		.map_ok(Txn::execute)
		.await
}

/// Stages into `txn` the replacement of all of a room's forward extremities
/// by `event_ids`.
///
/// Every stored row is deleted before the new ones are put, so a surviving
/// leaf named in `event_ids` stays. A failed read of the old rows returns its
/// error, since the replacement would leave rows it never read beside the new
/// band.
#[implement(Service)]
pub async fn stage_forward_extremities<'a, I>(
	&'a self,
	txn: Txn,
	room_id: &'a RoomId,
	event_ids: I,
	_state_lock: &'a RoomMutexGuard,
) -> Result<Txn>
where
	I: Iterator<Item = &'a EventId> + Send + 'a,
{
	let prefix = (room_id, Interfix);
	let leaves = &self.db.roomid_pduleaves;
	let keys = leaves.keys_prefix_raw(&prefix);

	#[cfg(test)]
	let keys = self.leaf_scan.scan(keys);

	let txn = keys
		.ready_try_fold(txn, |mut txn, key| {
			txn.del_raw(leaves, key);
			Ok(txn)
		})
		.await?;

	let txn = event_ids.fold(txn, |mut txn, event_id| {
		txn.put_raw(leaves, (room_id, event_id), event_id);
		txn
	});

	Ok(txn)
}

/// Deletes every stored forward extremity for a room.
///
/// Cursor errors are ignored, so this best-effort cleanup always returns
/// success after removing every row it can read.
#[implement(Service)]
pub(super) async fn delete_all_rooms_forward_extremities(&self, room_id: &RoomId) -> Result {
	let prefix = (room_id, Interfix);

	self.db
		.roomid_pduleaves
		.keys_prefix_raw(&prefix)
		.ignore_err()
		.ready_for_each(|key| {
			trace!("Removing key: {key:?}");
			self.db.roomid_pduleaves.remove(key);
		})
		.await;

	Ok(())
}
