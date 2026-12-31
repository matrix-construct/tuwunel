//! Encodes room state snapshots as compact parent-linked deltas.
//!
//! Each state entry combines a short state key with a short event ID in a
//! fixed-width record. Reconstructed parent chains are cached to make repeated
//! state resolution inexpensive while bounding persistent diff depth.

#[cfg(test)]
mod tests;

use std::{
	collections::{BTreeSet, HashMap},
	fmt::{Debug, Write},
	sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt};
use lru_cache::LruCache;
use ruma::{EventId, OwnedEventId, RoomId};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	at, checked, err, expected, implement,
	result::NotFound,
	utils,
	utils::{
		bytes,
		math::usize_from_f64,
		stream::{IterStream, TryBroadbandExt},
		sys::compute::parallelism_scaled_u32,
	},
};
use tuwunel_database::{Map, Txn};
use tuwunel_matrix::room::state::resolution::StateMap;

use crate::rooms::{
	manifold::Change,
	short::{ShortEventId, ShortId, ShortStateHash, ShortStateKey},
};

const CACHED_STATES_PER_CORE: u32 = 100;

/// Persists, reconstructs, and caches compressed room state snapshots.
///
/// New snapshots are stored as bounded delta chains and flattened when their
/// depth or relative size becomes inefficient. Cached chain entries include
/// both each frame's delta and its fully materialized state.
pub struct Service {
	/// Reconstructed state chains keyed by their requested short state hash.
	pub stateinfo_cache: Mutex<StateInfoLruCache>,
	db: Data,
	services: Arc<crate::services::OnceServices>,
}

struct Data {
	shortstatehash_statediff: Arc<Map>,
}

/// One state as a delta against a parent state.
///
/// `added` and `removed` are the compressed entries this state adds to and
/// removes from its parent chain's accumulation; a `None` parent makes
/// `added` the full state.
#[derive(Clone)]
pub(crate) struct StateDiff {
	/// Parent snapshot against which this delta is applied, if any.
	pub(crate) parent: Option<ShortStateHash>,

	/// Compressed entries added to the parent snapshot.
	pub(crate) added: Arc<CompressedState>,

	/// Compressed entries removed from the parent snapshot.
	pub(crate) removed: Arc<CompressedState>,
}

/// Describes one materialized frame in a compressed state chain.
///
/// Frames are ordered from the root snapshot toward the requested snapshot.
/// Each frame retains its local delta alongside the resulting full state.
#[derive(Clone, Default)]
pub struct ShortStateInfo {
	/// Short hash identifying this state frame.
	pub shortstatehash: ShortStateHash,

	/// Fully materialized state after applying this frame.
	pub full_state: Arc<CompressedState>,

	/// Entries added by this frame relative to its parent.
	pub added: Arc<CompressedState>,

	/// Entries removed by this frame relative to its parent.
	pub removed: Arc<CompressedState>,
}

/// Reports a saved snapshot and its change from the room's previous state.
///
/// An unchanged snapshot reuses its short hash and returns empty added and
/// removed sets.
#[derive(Clone, Default)]
pub struct HashSetCompressStateEvent {
	/// Short hash identifying the saved snapshot.
	pub shortstatehash: ShortStateHash,

	/// Entries present only in the saved snapshot.
	pub added: Arc<CompressedState>,

	/// Entries present only in the previous snapshot.
	pub removed: Arc<CompressedState>,
}

/// A snapshot's change from its parent, to store as a delta.
///
/// The sibling estimate guides which layer the delta joins; it is not stored
/// in the row.
pub struct Delta {
	/// Compressed entries the snapshot adds to its parent.
	pub added: Arc<CompressedState>,

	/// Compressed entries the snapshot removes from its parent.
	pub removed: Arc<CompressedState>,

	/// How many entries a sibling snapshot's delta is expected to differ by;
	/// against it, the delta's size decides whether it layers on its parent.
	pub diff_to_sibling: usize,
}

type StateInfoLruCache = LruCache<ShortStateHash, ShortStateInfoVec>;
type ShortStateInfoVec = Vec<ShortStateInfo>;

/// Ordered set of compressed state-key and event-ID pairs.
///
/// Ordering makes hashing, differences, and persistent serialization
/// deterministic for the same logical state.
pub type CompressedState = BTreeSet<CompressedStateEvent>;

/// Fixed-width encoding of one short state key and short event ID.
///
/// The first eight big-endian bytes hold the state key and the remaining eight
/// hold the event ID.
pub type CompressedStateEvent = [u8; 2 * size_of::<ShortId>()];

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		let config = &args.server.config;
		let cached_states = parallelism_scaled_u32(CACHED_STATES_PER_CORE);
		let cache_capacity = f64::from(cached_states) * config.cache.capacity_modifier;

		Ok(Arc::new(Self {
			stateinfo_cache: LruCache::new(usize_from_f64(cache_capacity)?).into(),
			db: Data {
				shortstatehash_statediff: args.db["shortstatehash_statediff"].clone(),
			},
			services: args.services.clone(),
		}))
	}

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let (cache_len, ents) = {
			let cache = self.stateinfo_cache.lock().expect("locked");
			let ents = cache
				.iter()
				.map(at!(1))
				.flat_map(|vec| vec.iter())
				.fold(HashMap::new(), |mut ents, ssi| {
					for cs in &[&ssi.added, &ssi.removed, &ssi.full_state] {
						ents.insert(Arc::as_ptr(cs), compressed_state_size(cs));
					}

					ents
				});

			(cache.len(), ents)
		};

		let ents_len = ents.len();
		let bytes = ents
			.values()
			.copied()
			.fold(0_usize, usize::saturating_add);

		let bytes = bytes::pretty(bytes);
		writeln!(out, "- stateinfo_cache: {cache_len} entries, {ents_len} states ({bytes})")?;

		Ok(())
	}

	async fn clear_cache(&self) {
		self.stateinfo_cache
			.lock()
			.expect("locked")
			.clear();
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Loads and materializes the parent chain for a short state hash.
///
/// The returned frames are ordered root-first and include each frame's full
/// state plus its added and removed entries. A previously reconstructed chain
/// is returned from the LRU cache.
#[implement(Service)]
#[tracing::instrument(name = "load", level = "debug", skip(self))]
pub async fn load_shortstatehash_info(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<ShortStateInfoVec> {
	if let Some(r) = self
		.stateinfo_cache
		.lock()?
		.get_mut(&shortstatehash)
	{
		return Ok(r.clone());
	}

	let stack = self
		.new_shortstatehash_info(shortstatehash)
		.await?;

	self.cache_shortstatehash_info(shortstatehash, stack.clone())
		.await?;

	Ok(stack)
}

/// Caches a reconstructed state chain under its requested short hash.
///
/// Lock poisoning is reported without modifying the cache.
#[implement(Service)]
#[tracing::instrument(
		name = "cache",
		level = "debug",
		skip_all,
		fields(
			?shortstatehash,
			stack = stack.len(),
		),
	)]
async fn cache_shortstatehash_info(
	&self,
	shortstatehash: ShortStateHash,
	stack: ShortStateInfoVec,
) -> Result {
	self.stateinfo_cache
		.lock()?
		.insert(shortstatehash, stack);

	Ok(())
}

#[implement(Service)]
async fn new_shortstatehash_info(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<ShortStateInfoVec> {
	let StateDiff { parent, added, removed } = self.get_statediff(shortstatehash).await?;

	let Some(parent) = parent else {
		return Ok(vec![ShortStateInfo {
			shortstatehash,
			full_state: added.clone(),
			added,
			removed,
		}]);
	};

	let mut stack = Box::pin(self.load_shortstatehash_info(parent)).await?; // recursion cycle

	let top = stack.last().expect("at least one frame");

	let mut full_state = (*top.full_state).clone();
	full_state.extend(added.iter().copied());

	let removed = (*removed).clone();
	for r in &removed {
		full_state.remove(r);
	}

	stack.push(ShortStateInfo {
		shortstatehash,
		added,
		removed: Arc::new(removed),
		full_state: Arc::new(full_state),
	});

	Ok(stack)
}

/// Compresses a state map, interning each state key and event ID that has no
/// short ID yet.
///
/// The state keys are interned first, then the event IDs in one read.
///
/// # Errors
///
/// Returns an error when a state key's or an event's mapping cannot be read.
#[implement(Service)]
pub async fn compress_state_map(
	&self,
	state: &StateMap<OwnedEventId>,
) -> Result<Arc<CompressedState>> {
	let entries: Vec<(ShortStateKey, &EventId)> = state
		.iter()
		.try_stream()
		.broad_and_then(async |((event_type, state_key), event_id)| {
			self.services
				.short
				.get_or_create_shortstatekey(event_type, state_key)
				.map_ok(|shortstatekey| (shortstatekey, event_id.as_ref()))
				.await
		})
		.try_collect()
		.await?;

	let entries = entries
		.iter()
		.map(|(shortstatekey, event_id)| (shortstatekey, *event_id));

	self.compress_state_events(entries)
		.try_collect()
		.map_ok(Arc::new)
		.await
}

/// Streams a compressed delta's added cells as changes by their keys.
///
/// The changes keep the delta's order, each naming its event by the short ID the
/// delta holds. A cell whose state key does not resolve is an error in its place.
#[implement(Service)]
pub fn added_changes<'a>(
	&'a self,
	added: &'a CompressedState,
) -> impl Stream<Item = Result<Change>> + Send + 'a {
	let cells = added
		.iter()
		.copied()
		.map(parse_compressed_state_event);

	let shorteventids = cells.clone().map(at!(1)).stream();

	self.services
		.short
		.multi_get_statekey_from_short(cells.map(at!(0)).stream())
		.zip(shorteventids)
		.map(|(key, shorteventid)| key.map(|key| (key, Some(shorteventid))))
}

/// Compresses a stream of state-key and event-ID pairs.
///
/// Missing short event IDs are allocated as the returned stream is polled, and
/// each result packs both short IDs into the fixed-width representation.
///
/// # Errors
///
/// Yields an error for an entry whose event mapping cannot be read.
#[implement(Service)]
pub fn compress_state_events<'a, I>(
	&'a self,
	state: I,
) -> impl Stream<Item = Result<CompressedStateEvent>> + Send + 'a
where
	I: Iterator<Item = (&'a ShortStateKey, &'a EventId)> + Clone + Debug + Send + 'a,
{
	let event_ids = state.clone().map(at!(1));

	let short_event_ids = self
		.services
		.short
		.multi_get_or_create_shorteventid(event_ids);

	state
		.stream()
		.map(at!(0))
		.zip(short_event_ids)
		.map(|(shortstatekey, shorteventid)| {
			shorteventid.map(|shorteventid| compress_state_event(*shortstatekey, shorteventid))
		})
}

/// Compresses one state key and event ID into its fixed-width representation.
///
/// A short event ID is allocated first when the event has not been seen.
///
/// # Errors
///
/// Returns an error when the event mapping cannot be read.
#[implement(Service)]
pub async fn compress_state_event(
	&self,
	shortstatekey: ShortStateKey,
	event_id: &EventId,
) -> Result<CompressedStateEvent> {
	let shorteventid = self
		.services
		.short
		.get_or_create_shorteventid(event_id)
		.await?;

	Ok(compress_state_event(shortstatekey, shorteventid))
}

/// Saves a complete compressed snapshot and reports its previous-state delta.
///
/// An existing content hash is reused; otherwise the short hash and delta row
/// are created together. A room with no current snapshot has no parent, and an
/// exactly unchanged snapshot returns empty sets.
///
/// # Errors
///
/// A missing room pointer or digest mapping is allowed. Any other lookup error
/// returns, as does a failure to load an existing pointer's snapshot chain: a
/// pointer or chain read as absent would store a root delta and report the whole
/// state as added, and a mapping read as absent would store the snapshot under a
/// second identifier.
#[implement(Service)]
#[tracing::instrument(skip(self, new_state_ids_compressed), level = "debug")]
pub async fn save_state(
	&self,
	room_id: &RoomId,
	new_state_ids_compressed: Arc<CompressedState>,
) -> Result<HashSetCompressStateEvent> {
	let previous_shortstatehash = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
		.present()?;

	self.save_state_on(new_state_ids_compressed, previous_shortstatehash)
		.await
}

/// Saves a complete compressed snapshot as [`Service::save_state`] does, its
/// delta laid out on `previous_shortstatehash`, the room's snapshot as the
/// caller read it.
///
/// A caller holding the room's state lock reads the pointer once and keeps it
/// as the parent of the room's next transition.
///
/// # Errors
///
/// As [`Service::save_state`], less the pointer read.
#[implement(Service)]
#[tracing::instrument(skip(self, new_state_ids_compressed), level = "debug")]
pub async fn save_state_on(
	&self,
	new_state_ids_compressed: Arc<CompressedState>,
	previous_shortstatehash: Option<ShortStateHash>,
) -> Result<HashSetCompressStateEvent> {
	let state_hash = utils::calculate_hash(
		new_state_ids_compressed
			.iter()
			.map(|bytes| &bytes[..]),
	);

	let existing_shortstatehash = self
		.services
		.short
		.get_shortstatehash(&state_hash)
		.await
		.present()?;

	if let Some(new_shortstatehash) = existing_shortstatehash
		.filter(|&new_shortstatehash| previous_shortstatehash.eq(&Some(new_shortstatehash)))
	{
		return Ok(HashSetCompressStateEvent {
			shortstatehash: new_shortstatehash,
			..Default::default()
		});
	}

	let states_parents = if let Some(p) = previous_shortstatehash {
		self.load_shortstatehash_info(p).await?
	} else {
		ShortStateInfoVec::new()
	};

	let (statediffnew, statediffremoved) = if let Some(parent_stateinfo) = states_parents.last() {
		let statediffnew: CompressedState = new_state_ids_compressed
			.difference(&parent_stateinfo.full_state)
			.copied()
			.collect();

		let statediffremoved: CompressedState = parent_stateinfo
			.full_state
			.difference(&new_state_ids_compressed)
			.copied()
			.collect();

		(Arc::new(statediffnew), Arc::new(statediffremoved))
	} else {
		(new_state_ids_compressed, Arc::new(CompressedState::new()))
	};

	let save_statediff = |txn: &mut Txn, shortstatehash| {
		let delta = Delta {
			added: statediffnew.clone(),
			removed: statediffremoved.clone(),
			diff_to_sibling: 2, // every state change is 2 event changes on average
		};

		self.save_state_from_diff(txn, shortstatehash, delta, &states_parents)
	};

	let new_shortstatehash = if let Some(new_shortstatehash) = existing_shortstatehash {
		new_shortstatehash
	} else {
		self.services
			.short
			.get_or_create_shortstatehash(&state_hash, save_statediff)
			.await?
			.0
	};

	Ok(HashSetCompressStateEvent {
		shortstatehash: new_shortstatehash,
		added: statediffnew,
		removed: statediffremoved,
	})
}

/// Stages a snapshot's delta under its short state hash.
///
/// [`state_diff`] selects the parent layer. The caller commits the
/// transaction.
#[implement(Service)]
pub fn save_state_from_diff(
	&self,
	txn: &mut Txn,
	shortstatehash: ShortStateHash,
	delta: Delta,
	parents: &[ShortStateInfo],
) -> Result {
	let diff = state_diff(delta, parents)?;

	self.save_statediff(txn, shortstatehash, &diff);

	Ok(())
}

/// Lays out a snapshot's delta as the one row stored for it.
///
/// Chains deeper than three parent frames, or deltas too large relative to
/// their parent, are recursively flattened into an earlier layer. The row does
/// not depend on the short state hash it is stored under, so a caller can lay
/// it out before taking that hash.
pub(crate) fn state_diff(delta: Delta, parents: &[ShortStateInfo]) -> Result<StateDiff> {
	let Delta { added, removed, diff_to_sibling } = delta;
	let added_len = added.len();
	let removed_len = removed.len();
	let diffsum = checked!(added_len + removed_len)?;

	let Some((parent, earlier)) = parents.split_last() else {
		return Ok(StateDiff { parent: None, added, removed });
	};

	let parent_added_len = parent.added.len();
	let parent_removed_len = parent.removed.len();
	let parent_diff = checked!(parent_added_len + parent_removed_len)?;

	if parents.len() > 3
		|| checked!(diffsum * diffsum)? >= checked!(2 * diff_to_sibling * parent_diff)?
	{
		let (added, removed) = folded(parent, &added, &removed);
		let delta = Delta { added, removed, diff_to_sibling: diffsum };

		return state_diff(delta, earlier);
	}

	Ok(StateDiff {
		parent: Some(parent.shortstatehash),
		added,
		removed,
	})
}

/// Folds a delta into its parent's layer, giving the layer that replaces the
/// parent's.
///
/// An entry the delta removes that the parent added is forgotten, as is one it
/// adds that the parent removed.
fn folded(
	parent: &ShortStateInfo,
	added: &CompressedState,
	removed: &CompressedState,
) -> (Arc<CompressedState>, Arc<CompressedState>) {
	let parent_added = (*parent.added).clone();
	let parent_removed = (*parent.removed).clone();
	let (layer_removed, layer_added) = cancelled(parent_removed, parent_added, removed);
	let (layer_added, layer_removed) = cancelled(layer_added, layer_removed, added);

	(Arc::new(layer_added), Arc::new(layer_removed))
}

/// Adds to `kept` each of `entries` that cancels none in `opposite`, removing
/// from `opposite` each that does.
///
/// Returns `(kept, opposite)` in that order; `folded` swaps the two roles
/// between its calls.
fn cancelled(
	mut kept: CompressedState,
	mut opposite: CompressedState,
	entries: &CompressedState,
) -> (CompressedState, CompressedState) {
	kept.extend(
		entries
			.iter()
			.copied()
			.filter(|entry| !opposite.remove(entry)),
	);

	(kept, opposite)
}

/// Reads one state's delta row into its typed form.
///
/// Rows round-trip through [`save_statediff`], the pair being the only
/// codec for the statediff encoding.
///
/// # Panics
///
/// Panics if a stored delta row is shorter than its eight-byte parent prefix.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug", name = "get")]
pub(crate) async fn get_statediff(&self, shortstatehash: ShortStateHash) -> Result<StateDiff> {
	const BUFSIZE: usize = size_of::<ShortStateHash>();
	const STRIDE: usize = size_of::<ShortStateHash>();

	let value = self
		.db
		.shortstatehash_statediff
		.aqry::<BUFSIZE, _>(&shortstatehash)
		.await
		.map_err(|e| {
			err!(Database("Failed to find StateDiff from short {shortstatehash:?}: {e}"))
		})?;

	let parent = utils::u64_from_bytes(&value[0..size_of::<u64>()])
		.ok()
		.take_if(|parent| *parent != 0);

	debug_assert!(value.len().is_multiple_of(STRIDE), "value not aligned to stride");
	let _num_values = value.len() / STRIDE;

	let mut add_mode = true;
	let mut added = CompressedState::new();
	let mut removed = CompressedState::new();

	let mut i = STRIDE;
	while let Some(v) = value.get(i..expected!(i + 2 * STRIDE)) {
		if add_mode && v.starts_with(&0_u64.to_be_bytes()) {
			add_mode = false;
			i = expected!(i + STRIDE);
			continue;
		}
		if add_mode {
			added.insert(v.try_into()?);
		} else {
			removed.insert(v.try_into()?);
		}
		i = expected!(i + 2 * STRIDE);
	}

	Ok(StateDiff {
		parent,
		added: Arc::new(added),
		removed: Arc::new(removed),
	})
}

/// Serializes one state's delta into the caller's transaction.
///
/// Added and removed entries are emitted in sorted set order. The removed run
/// follows an all-zero sentinel only when it is nonempty, and this method does
/// not execute the transaction.
#[implement(Service)]
pub(crate) fn save_statediff(
	&self,
	txn: &mut Txn,
	shortstatehash: ShortStateHash,
	diff: &StateDiff,
) {
	let event_count = diff
		.added
		.len()
		.saturating_add(diff.removed.len());

	let event_bytes = event_count.saturating_mul(size_of::<CompressedStateEvent>());
	let separator_bytes =
		usize::from(!diff.removed.is_empty()).saturating_mul(size_of::<ShortStateHash>());

	let capacity = size_of::<ShortStateHash>()
		.saturating_add(event_bytes)
		.saturating_add(separator_bytes);

	let parent = diff.parent.unwrap_or(0_u64);
	let mut value = Vec::<u8>::with_capacity(capacity);
	value.extend_from_slice(&parent.to_be_bytes());

	for new in diff.added.iter() {
		value.extend_from_slice(&new[..]);
	}

	if !diff.removed.is_empty() {
		value.extend_from_slice(&0_u64.to_be_bytes());
		for removed in diff.removed.iter() {
			value.extend_from_slice(&removed[..]);
		}
	}

	txn.insert_raw(&self.db.shortstatehash_statediff, shortstatehash.to_be_bytes(), value);
}

/// Packs a short state key and short event ID into one compressed record.
///
/// Both IDs use big-endian encoding so byte ordering follows numeric ordering.
#[inline]
#[must_use]
pub(crate) fn compress_state_event(
	shortstatekey: ShortStateKey,
	shorteventid: ShortEventId,
) -> CompressedStateEvent {
	const SIZE: usize = size_of::<CompressedStateEvent>();

	let mut v = ArrayVec::<u8, SIZE>::new();
	v.extend(shortstatekey.to_be_bytes());
	v.extend(shorteventid.to_be_bytes());
	v.as_ref()
		.try_into()
		.expect("failed to create CompressedStateEvent")
}

/// Unpacks a compressed state record into its two short IDs.
///
/// This is the inverse of [`compress_state_event`].
#[inline]
#[must_use]
pub(crate) fn parse_compressed_state_event(
	compressed_event: CompressedStateEvent,
) -> (ShortStateKey, ShortEventId) {
	use utils::u64_from_u8;

	let shortstatekey = u64_from_u8(&compressed_event[0..size_of::<ShortStateKey>()]);
	let shorteventid = u64_from_u8(&compressed_event[size_of::<ShortStateKey>()..]);

	(shortstatekey, shorteventid)
}

#[inline]
fn compressed_state_size(compressed_state: &CompressedState) -> usize {
	compressed_state
		.len()
		.checked_mul(size_of::<CompressedStateEvent>())
		.expect("CompressedState size overflow")
}
