//! Compact numeric identifiers for room and event data.
//!
//! The service maps event IDs, state keys, state hashes, and room IDs into a shared global sequence
//! space. Event IDs and state keys have paired forward and reverse mappings. State hashes have a
//! partial forward index and no reverse mapping; room IDs have only a forward mapping.

#[cfg(test)]
mod tests;

use std::{borrow::Borrow, sync::Arc};

use futures::{FutureExt, Stream, StreamExt, TryStreamExt, pin_mut};
use ruma::{EventId, OwnedEventId, OwnedRoomId, RoomId, events::StateEventType};
use serde::Deserialize;
use tuwunel_core::{
	Err, Result, err, implement,
	result::NotFound,
	utils::{
		IterStream, MutexMap,
		hash::sha256::Digest,
		stream::{ReadyExt, WidebandExt},
		u64_from_u8,
	},
};
use tuwunel_database::{Deserialized, Get, Handle, Map, Qry, Txn};
/// Numeric identifier types shared with Matrix data structures.
///
/// Aliases name the compact identifier contexts used by event, state-key, and room mappings.
pub use tuwunel_matrix::{ShortEventId, ShortId, ShortRoomId, ShortStateKey};
use tuwunel_matrix::{StateKey, TypeStateKey, room::state::resolution::StateMap};

/// Allocates and resolves compact identifiers used by room storage.
///
/// Per-identity locks serialize first allocation, and database transactions keep new forward and
/// reverse mappings consistent where both are stored.
pub struct Service {
	db: Data,
	creating: Creating,
	services: Arc<crate::services::OnceServices>,
}

struct Data {
	eventid_shorteventid: Arc<Map>,
	shorteventid_eventid: Arc<Map>,
	statekey_shortstatekey: Arc<Map>,
	shortstatekey_statekey: Arc<Map>,
	roomid_shortroomid: Arc<Map>,
	statehash_shortstatehash: Arc<Map>,
}

/// Serializes concurrent allocations so one identity maps to one short id.
///
/// A guard is held across both the re-read that detects a competing
/// allocation and the writes that publish this one. Entries exist only while
/// a caller holds or awaits one, so an uncontended allocation leaves nothing
/// behind.
#[derive(Default)]
struct Creating {
	shorteventid: MutexMap<OwnedEventId, ()>,
	shortstatekey: MutexMap<(StateEventType, StateKey), ()>,
	shortstatehash: MutexMap<Digest, ()>,
	shortroomid: MutexMap<OwnedRoomId, ()>,
}

/// Compact identifier assigned to a complete room state hash.
///
/// State-hash IDs share the global numeric sequence with the other short identifier families.
pub type ShortStateHash = ShortId;

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				eventid_shorteventid: args.db["eventid_shorteventid"].clone(),
				shorteventid_eventid: args.db["shorteventid_eventid"].clone(),
				statekey_shortstatekey: args.db["statekey_shortstatekey"].clone(),
				shortstatekey_statekey: args.db["shortstatekey_statekey"].clone(),
				roomid_shortroomid: args.db["roomid_shortroomid"].clone(),
				statehash_shortstatehash: args.db["statehash_shortstatehash"].clone(),
			},
			creating: Creating::default(),
			services: args.services.clone(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Resolves an event ID to its compact identifier, allocating only when its mapping is missing.
///
/// New allocations publish the forward and reverse mappings in one transaction. Concurrent callers
/// for the same event converge on one identifier.
///
/// # Errors
///
/// Returns an error when a lookup fails other than by a missing mapping, so an unreadable row
/// never mints a second identifier for its event.
///
/// # Panics
///
/// Panics when identifier dispatch or the paired mapping transaction fails.
#[implement(Service)]
pub async fn get_or_create_shorteventid(&self, event_id: &EventId) -> Result<ShortEventId> {
	if let Some(shorteventid) = self
		.get_shorteventid(event_id)
		.map(NotFound::present)
		.await?
	{
		return Ok(shorteventid);
	}

	self.create_shorteventid(event_id).await
}

/// Pairs each key of a state map with its event's short ID, allocating only for missing mappings.
///
/// The pairs keep the map's order.
///
/// # Errors
///
/// As [`Service::multi_get_or_create_shorteventid`], with the first failed event's error.
///
/// # Panics
///
/// As [`Service::multi_get_or_create_shorteventid`].
#[implement(Service)]
pub async fn get_or_create_short_state<'a>(
	&'a self,
	state: &'a StateMap<OwnedEventId>,
) -> Result<impl Iterator<Item = (&'a TypeStateKey, ShortEventId)> + Send> {
	let event_ids = state.values().map(AsRef::as_ref);
	let shorteventids: Vec<_> = self
		.multi_get_or_create_shorteventid(event_ids)
		.try_collect()
		.await?;

	let cells = state.keys().zip(shorteventids);

	Ok(cells)
}

/// Resolves each event ID to its short ID, allocating only for missing mappings.
///
/// Allocation runs ahead of consumer demand, so buffered allocations can
/// complete even when the caller stops early, at its first error included, and
/// later lookups reuse those identifiers.
///
/// # Errors
///
/// Yields an error for an event whose lookup fails other than by a missing mapping, so a failed
/// read never mints a second identifier for its event.
///
/// # Panics
///
/// Panics when an existing mapping is malformed, identifier dispatch fails, or a paired mapping
/// transaction fails.
#[implement(Service)]
pub fn multi_get_or_create_shorteventid<'a, I>(
	&'a self,
	event_ids: I,
) -> impl Stream<Item = Result<ShortEventId>> + Send + '_
where
	I: Iterator<Item = &'a EventId> + Clone + Send + 'a,
{
	event_ids
		.clone()
		.stream()
		.get(&self.db.eventid_shorteventid)
		.zip(event_ids.into_iter().stream())
		.wide_then(async |(result, event_id)| match stored_shorteventid(result)? {
			| Some(short) => Ok(short),
			| None => self.create_shorteventid(event_id).await,
		})
}

/// Decodes a batched mapping read, where only a missing mapping reads as `None`.
fn stored_shorteventid(read: Result<Handle<'_>>) -> Result<Option<ShortEventId>> {
	read.present()
		.map(|row| row.as_deref().map(u64_from_u8))
}

#[implement(Service)]
async fn create_shorteventid(&self, event_id: &EventId) -> Result<ShortEventId> {
	let _lock = self.creating.shorteventid.lock(event_id).await;

	if let Some(shorteventid) = self
		.get_shorteventid(event_id)
		.map(NotFound::present)
		.await?
	{
		return Ok(shorteventid);
	}

	let short = self.services.globals.next_count();
	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.shorteventid_eventid, (*short).to_be_bytes(), event_id);
	txn.insert_raw(&self.db.eventid_shorteventid, event_id, (*short).to_be_bytes());
	txn.execute();

	Ok(*short)
}

/// Resolves an event ID to its existing compact identifier.
///
/// Missing or malformed mappings are returned as database errors.
#[implement(Service)]
pub async fn get_shorteventid(&self, event_id: &EventId) -> Result<ShortEventId> {
	self.db
		.eventid_shorteventid
		.get(event_id)
		.await
		.deserialized()
}

/// Resolves a state event type and key, allocating an identifier only when its mapping is missing.
///
/// New allocations publish the forward and reverse mappings in one transaction. Concurrent callers
/// for the same pair converge on one identifier.
///
/// # Errors
///
/// Returns an error when a lookup fails other than by a missing mapping, so an unreadable row
/// never mints a second identifier for its pair.
///
/// # Panics
///
/// Panics when identifier dispatch or the paired mapping transaction fails.
#[implement(Service)]
pub async fn get_or_create_shortstatekey(
	&self,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<ShortStateKey> {
	if let Some(shortstatekey) = self
		.get_shortstatekey(event_type, state_key)
		.map(NotFound::present)
		.await?
	{
		return Ok(shortstatekey);
	}

	self.create_shortstatekey(event_type, state_key)
		.await
}

#[implement(Service)]
async fn create_shortstatekey(
	&self,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<ShortStateKey> {
	let owned_key = (event_type.clone(), StateKey::from_str(state_key));
	let _lock = self.creating.shortstatekey.lock(&owned_key).await;

	if let Some(shortstatekey) = self
		.get_shortstatekey(event_type, state_key)
		.map(NotFound::present)
		.await?
	{
		return Ok(shortstatekey);
	}

	let key = (event_type, state_key);
	let shortstatekey = self.services.globals.next_count();
	let mut txn = self.services.db.txn();

	txn.put(&self.db.shortstatekey_statekey, *shortstatekey, key);
	txn.put(&self.db.statekey_shortstatekey, key, *shortstatekey);
	txn.execute();

	Ok(*shortstatekey)
}

/// Resolves a state event type and key to its existing compact identifier.
///
/// The event type and state key together form the forward lookup key. Missing or malformed mappings
/// are returned as database errors.
#[implement(Service)]
pub async fn get_shortstatekey(
	&self,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<ShortStateKey> {
	let key = (event_type, state_key);
	self.db
		.statekey_shortstatekey
		.qry(&key)
		.await
		.deserialized()
}

/// Resolves a compact event identifier through the reverse mapping.
///
/// The caller selects a deserializable event-ID representation whose owned form can be borrowed as
/// [`EventId`]. Missing or malformed rows are reported with the compact identifier.
#[implement(Service)]
pub async fn get_eventid_from_short<Id>(&self, shorteventid: ShortEventId) -> Result<Id>
where
	Id: for<'de> Deserialize<'de> + Send + Sized + ToOwned,
	<Id as ToOwned>::Owned: Borrow<EventId>,
{
	const BUFSIZE: usize = size_of::<ShortEventId>();

	self.db
		.shorteventid_eventid
		.aqry::<BUFSIZE, _>(&shorteventid)
		.await
		.deserialized()
		.map_err(|e| err!(Database("Failed to find EventId from short {shorteventid:?}: {e:?}")))
}

/// Resolves a stream of compact event identifiers through the reverse mapping.
///
/// Input order is preserved. Each output carries its own lookup or deserialization result.
#[implement(Service)]
pub fn multi_get_eventid_from_short<'a, Id, S>(
	&'a self,
	shorteventid: S,
) -> impl Stream<Item = Result<Id>> + Send + 'a
where
	S: Stream<Item = ShortEventId> + Send + 'a,
	Id: for<'de> Deserialize<'de> + Send + Sized + ToOwned + 'a,
	<Id as ToOwned>::Owned: Borrow<EventId>,
{
	shorteventid
		.qry(&self.db.shorteventid_eventid)
		.map(Deserialized::deserialized)
}

/// Resolves a compact state-key identifier to its event type and state key.
///
/// Missing or malformed reverse mappings are returned as database errors that identify the compact
/// value.
#[implement(Service)]
pub async fn get_statekey_from_short(
	&self,
	shortstatekey: ShortStateKey,
) -> Result<(StateEventType, StateKey)> {
	const BUFSIZE: usize = size_of::<ShortStateKey>();

	self.db
		.shortstatekey_statekey
		.aqry::<BUFSIZE, _>(&shortstatekey)
		.await
		.deserialized()
		.map_err(|e| {
			err!(Database(
				"Failed to find (StateEventType, state_key) from short {shortstatekey:?}: {e:?}"
			))
		})
}

/// Resolves a stream of compact state-key identifiers through the reverse mapping.
///
/// Input order is preserved. Each output carries its own lookup or deserialization result.
#[implement(Service)]
pub fn multi_get_statekey_from_short<'a, S>(
	&'a self,
	shortstatekey: S,
) -> impl Stream<Item = Result<(StateEventType, StateKey)>> + Send + 'a
where
	S: Stream<Item = ShortStateKey> + Send + 'a,
{
	shortstatekey
		.qry(&self.db.shortstatekey_statekey)
		.map(Deserialized::deserialized)
}

/// Resolves a state hash, allocating a compact identifier only when its mapping is missing.
///
/// The returned boolean is `true` when the mapping already existed, in which case the callback is
/// skipped. For a new identifier, `write_statediff` stages its associated state diff in the same
/// transaction as the mapping.
///
/// # Errors
///
/// Returns an error when a lookup fails other than by a missing mapping, so an unreadable row
/// never mints a second identifier for its digest, or when `write_statediff` rejects the new state
/// diff. Neither row is committed.
///
/// # Panics
///
/// Panics when identifier dispatch or the mapping and state-diff transaction fails.
#[implement(Service)]
pub async fn get_or_create_shortstatehash<F>(
	&self,
	state_hash: &Digest,
	write_statediff: F,
) -> Result<(ShortStateHash, bool)>
where
	F: FnOnce(&mut Txn, ShortStateHash) -> Result,
{
	if let Some(shortstatehash) = self
		.get_shortstatehash(state_hash)
		.map(NotFound::present)
		.await?
	{
		return Ok((shortstatehash, true));
	}

	self.create_shortstatehash(state_hash, write_statediff)
		.await
}

#[implement(Service)]
async fn create_shortstatehash<F>(
	&self,
	state_hash: &Digest,
	write_statediff: F,
) -> Result<(ShortStateHash, bool)>
where
	F: FnOnce(&mut Txn, ShortStateHash) -> Result,
{
	let _lock = self
		.creating
		.shortstatehash
		.lock(state_hash)
		.await;

	if let Some(shortstatehash) = self
		.get_shortstatehash(state_hash)
		.map(NotFound::present)
		.await?
	{
		return Ok((shortstatehash, true));
	}

	let shortstatehash = self.services.globals.next_count();
	let mut txn = self.services.db.txn();

	txn.insert_raw(
		&self.db.statehash_shortstatehash,
		state_hash,
		(*shortstatehash).to_be_bytes(),
	);
	write_statediff(&mut txn, *shortstatehash)?;
	txn.execute();

	Ok((*shortstatehash, false))
}

/// Resolves a state hash to its existing compact identifier.
///
/// Missing or malformed mappings are returned as database errors.
#[implement(Service)]
pub async fn get_shortstatehash(&self, state_hash: &Digest) -> Result<ShortStateHash> {
	self.db
		.statehash_shortstatehash
		.get(state_hash)
		.await
		.deserialized()
}

/// Resolves a room ID to its existing compact identifier.
///
/// Missing or malformed mappings are returned as database errors.
#[implement(Service)]
pub async fn get_shortroomid(&self, room_id: &RoomId) -> Result<ShortRoomId> {
	self.db
		.roomid_shortroomid
		.get(room_id)
		.await
		.deserialized()
}

/// Resolves a compact room identifier by scanning the forward mapping.
///
/// Room identifiers have no dedicated reverse map, so the first matching value is returned.
/// Unreadable rows are skipped during the scan.
#[implement(Service)]
pub async fn get_roomid_from_short(&self, shortroomid_: ShortRoomId) -> Result<OwnedRoomId> {
	let stream = self.iter_shortroomids();

	pin_mut!(stream);
	stream
		.ready_find(|&(_, shortroomid)| shortroomid == shortroomid_)
		.map(|found| found.map(|(room_id, _)| room_id.to_owned()))
		.await
		.ok_or_else(|| err!(Database("Failed to find RoomId from {shortroomid_:?}")))
}

/// Streams every room ID with its compact identifier.
///
/// This scan is the only way back from a compact room identifier, so resolve
/// several in one pass. Each borrowed ID is valid only until the next poll, and
/// unreadable rows are skipped.
#[implement(Service)]
pub fn iter_shortroomids(&self) -> impl Stream<Item = (&RoomId, ShortRoomId)> + Send + '_ {
	self.db
		.roomid_shortroomid
		.stream()
		.ready_filter_map(Result::ok)
}

/// Resolves a room ID to its compact identifier, allocating only when its mapping is missing.
///
/// Room mappings are stored only in the forward direction. Concurrent callers for the same room
/// converge on one identifier.
///
/// # Errors
///
/// Returns an error when a lookup fails other than by a missing mapping, so an unreadable row
/// never mints a second identifier for its room.
///
/// # Panics
///
/// Panics when identifier dispatch or storing the forward mapping fails.
#[implement(Service)]
pub async fn get_or_create_shortroomid(&self, room_id: &RoomId) -> Result<ShortRoomId> {
	if let Some(shortroomid) = self
		.get_shortroomid(room_id)
		.map(NotFound::present)
		.await?
	{
		return Ok(shortroomid);
	}

	self.create_shortroomid(room_id).await
}

#[implement(Service)]
async fn create_shortroomid(&self, room_id: &RoomId) -> Result<ShortRoomId> {
	const BUFSIZE: usize = size_of::<ShortRoomId>();

	let _lock = self.creating.shortroomid.lock(room_id).await;

	if let Some(shortroomid) = self
		.get_shortroomid(room_id)
		.map(NotFound::present)
		.await?
	{
		return Ok(shortroomid);
	}

	let short = self.services.globals.next_count();

	debug_assert!(size_of_val(&*short) == BUFSIZE, "buffer requirement changed");

	self.db
		.roomid_shortroomid
		.raw_aput::<BUFSIZE, _, _>(room_id, *short);

	Ok(*short)
}

/// Deletes the compact identifier mapping for a room.
///
/// Only the forward room mapping is removed. Any unsuccessful existence check is returned as a
/// not-found database error.
#[implement(Service)]
pub async fn delete_shortroomid(&self, room_id: &RoomId) -> Result {
	if self
		.db
		.roomid_shortroomid
		.exists(room_id)
		.await
		.is_ok()
	{
		self.db.roomid_shortroomid.remove(room_id);
		Ok(())
	} else {
		Err!(Database("not found"))
	}
}
