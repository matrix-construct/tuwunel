//! Compact numeric identifiers for room and event data.
//!
//! The service maps event IDs and room IDs into a shared global sequence space. Event IDs have
//! paired forward and reverse mappings; room IDs have only a forward mapping.

#[cfg(test)]
mod tests;

use std::{borrow::Borrow, sync::Arc};

use futures::{FutureExt, Stream, StreamExt, TryStreamExt, pin_mut};
use ruma::{EventId, OwnedEventId, OwnedRoomId, RoomId};
use serde::Deserialize;
use tuwunel_core::{
	Err, Result, err, implement,
	result::NotFound,
	utils::{
		IterStream, MutexMap,
		stream::{ReadyExt, WidebandExt},
		u64_from_u8,
	},
};
use tuwunel_database::{Deserialized, Get, Handle, Map, Qry};
/// Numeric identifier types shared with Matrix data structures.
///
/// The identifiers have meaning only within the local database.
pub use tuwunel_matrix::{ShortEventId, ShortId, ShortRoomId};
use tuwunel_matrix::{TypeStateKey, room::state::resolution::StateMap};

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
	roomid_shortroomid: Arc<Map>,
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
	shortroomid: MutexMap<OwnedRoomId, ()>,
}

/// Compact identifier assigned to a complete room state.
///
/// State IDs share the global numeric sequence with the other short identifier families.
pub type ShortStateHash = ShortId;

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				eventid_shorteventid: args.db["eventid_shorteventid"].clone(),
				shorteventid_eventid: args.db["shorteventid_eventid"].clone(),
				roomid_shortroomid: args.db["roomid_shortroomid"].clone(),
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
