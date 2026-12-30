//! Reads events and short IDs from a historical room-state snapshot.
//!
//! A read takes a state handle, or the route a request already resolved for it,
//! and reads the store that route names. The reads that answer in short state
//! keys take a handle alone and read the legacy store, the only one that holds
//! such keys.
//!
//! Strict streams preserve snapshot and reverse-mapping errors, and the listings
//! of one type's state keys with their IDs yield each failure beside the entries
//! that resolved. The keyed streams keep an entry whose state key does not
//! resolve, beside no key, and the complete keyed read refuses one. The remaining
//! collection streams are intentionally best effort and omit unresolved entries.

#[cfg(test)]
mod tests;

use std::{
	collections::HashMap,
	convert::identity,
	ops::{
		Bound::{self, Excluded, Unbounded},
		Deref,
	},
	sync::Arc,
	vec::IntoIter,
};

use futures::{
	FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt,
	future::{ready, try_join},
	stream::{empty, unfold},
};
use ruma::{
	OwnedEventId, UserId,
	events::{
		StateEventType,
		room::{
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			member::{MembershipState, RoomMemberEventContent},
		},
	},
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Error, Result, at, err, implement, pair_of,
	utils::{
		result::{FlatOk, NotFound},
		stream::{
			BroadbandExt, IterStream, ReadyExt, TryIgnore, TryReadyExt, TryTools,
			automatic_amplification,
		},
	},
};
use tuwunel_matrix::{Event, EventTypeExt, Pdu, StateKey, TypeStateKey};

use super::{Base, Route};
use crate::rooms::{
	short::{ShortEventId, ShortStateHash, ShortStateKey},
	state_compressor::{
		CompressedState, CompressedStateEvent, compress_state_event, parse_compressed_state_event,
	},
	timeline::Mapped,
};

type Listing = ((Vec<StateKey>, Vec<ShortEventId>), Vec<Error>);

type EventIds = IntoIter<OwnedEventId>;

/// How many of each event's occurrences a read leaves out.
type Omitted = HashMap<ShortEventId, usize>;

/// A snapshot entry beside its key, `None` where the key does not resolve.
pub(super) type KeyedEntry = (Option<TypeStateKey>, ShortEventId);

/// Snapshot entries whose state keys one read resolves.
type Batch = Vec<(ShortStateKey, ShortEventId)>;

/// Reports whether a user was joined in a selected state snapshot.
///
/// Missing or invalid membership state is treated as `leave`, so lookup errors
/// return `false`.
#[implement(super::Service)]
#[inline]
pub async fn user_was_joined<'a, Handle>(&self, base: Handle, user_id: &UserId) -> bool
where
	Handle: Into<Base<'a>> + Send,
{
	matches!(self.user_membership(base, user_id).await, MembershipState::Join)
}

/// Reports whether a user was invited or joined in a selected state snapshot.
///
/// Missing or invalid membership state is treated as `leave`, so lookup errors
/// return `false`.
#[implement(super::Service)]
#[inline]
pub async fn user_was_invited<'a, Handle>(&self, base: Handle, user_id: &UserId) -> bool
where
	Handle: Into<Base<'a>> + Send,
{
	let membership = self.user_membership(base, user_id).await;

	matches!(membership, MembershipState::Join | MembershipState::Invite)
}

/// Returns a user's membership in a selected state snapshot.
///
/// Missing state, unavailable events, and invalid membership content all fall
/// back to [`MembershipState::Leave`].
#[implement(super::Service)]
pub async fn user_membership<'a, Handle>(&self, base: Handle, user_id: &UserId) -> MembershipState
where
	Handle: Into<Base<'a>> + Send,
{
	self.state_get_content(base, &StateEventType::RoomMember, user_id.as_str())
		.await
		.map_or(MembershipState::Leave, |c: RoomMemberEventContent| c.membership)
}

/// Returns a user's membership in a selected state snapshot.
///
/// An absent member event or invalid membership content is
/// [`MembershipState::Leave`]. A failure while loading the snapshot, or a
/// member event it names that cannot be loaded, is an error.
#[implement(super::Service)]
pub async fn try_user_membership<'a, Handle>(
	&self,
	base: Handle,
	user_id: &UserId,
) -> Result<MembershipState>
where
	Handle: Into<Base<'a>> + Send,
{
	self.try_state_get_content(base, &StateEventType::RoomMember, user_id.as_str())
		.map_ok(|content| {
			content.map_or(MembershipState::Leave, |c: RoomMemberEventContent| c.membership)
		})
		.await
}

/// MSC4115: the user's room membership "just after" the given PDU landed.
///
/// `pdu_shortstatehash` returns state-before-the-event, so a member event
/// targeting `user_id` overrides that lookup with its own content. Missing or
/// invalid state falls back to [`MembershipState::Leave`].
#[implement(super::Service)]
pub async fn user_membership_at_pdu(&self, user_id: &UserId, pdu: &Pdu) -> MembershipState {
	if let Some(membership) = pdu.membership_for(user_id) {
		return membership;
	}

	let Ok(shortstatehash) = self
		.services
		.state
		.pdu_shortstatehash(pdu.event_id())
		.await
	else {
		return MembershipState::Leave;
	};

	self.user_membership(shortstatehash, user_id)
		.await
}

/// Returns the room's history visibility in a selected state snapshot.
///
/// Missing, unreadable, or invalid history-visibility state falls back to
/// [`HistoryVisibility::Shared`], as the spec directs.
#[implement(super::Service)]
pub async fn history_visibility<'a, Handle>(&self, base: Handle) -> HistoryVisibility
where
	Handle: Into<Base<'a>> + Send,
{
	self.try_history_visibility(base)
		.unwrap_or_else(|_| HistoryVisibility::Shared)
		.await
}

/// Returns the room's history visibility in a selected state snapshot.
///
/// Absent or invalid history-visibility state is [`HistoryVisibility::Shared`].
/// Errors loading the snapshot or the event it names propagate.
#[implement(super::Service)]
pub async fn try_history_visibility<'a, Handle>(&self, base: Handle) -> Result<HistoryVisibility>
where
	Handle: Into<Base<'a>> + Send,
{
	let visibility = |c: RoomHistoryVisibilityEventContent| c.history_visibility;

	self.try_state_get_content(base, &StateEventType::RoomHistoryVisibility, "")
		.map_ok(|content| content.map_or(HistoryVisibility::Shared, visibility))
		.await
}

/// Deserializes one event's content from a selected state snapshot.
///
/// The event is selected by `(event_type, state_key)`. State, short-ID,
/// timeline, and content errors are returned to the caller.
#[implement(super::Service)]
pub async fn state_get_content<'a, T, Handle>(
	&self,
	base: Handle,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<T>
where
	T: for<'de> Deserialize<'de> + Send,
	Handle: Into<Base<'a>> + Send,
{
	self.state_get(base, event_type, state_key)
		.await
		.and_then(|event| event.get_content())
}

/// Deserializes one event's content from a selected state snapshot, keeping
/// an absent tuple apart from a failed read.
///
/// `None` when the snapshot holds no such tuple or the event's content does not
/// deserialize. A failure while loading the snapshot, or an event it names that
/// cannot be resolved or loaded, is an error, since a missing referenced event
/// is not an absent tuple.
#[implement(super::Service)]
pub async fn try_state_get_content<'a, T, Handle>(
	&self,
	base: Handle,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<T>>
where
	T: for<'de> Deserialize<'de> + Send,
	Handle: Into<Base<'a>> + Send,
{
	let Some(shorteventid) = self
		.state_find_shortid(base.into(), event_type, state_key)
		.await?
	else {
		return Ok(None);
	};

	let event_id: OwnedEventId = self
		.services
		.short
		.get_eventid_from_short(shorteventid)
		.await?;

	self.services
		.timeline
		.get_checked(&event_id)
		.map(|event: Result<Mapped<Pdu>>| match event? {
			| Mapped::Damaged =>
				Err!(Database("The timeline position of {event_id} is damaged.")),
			| Mapped::Event(event) => Ok(event.get_content().ok()),
		})
		.await
}

/// Reports whether a state snapshot contains one state tuple.
///
/// Failure to resolve the base's route or the tuple's short state key, or to
/// load the snapshot, is treated as absence.
#[implement(super::Service)]
pub async fn state_contains<'a, Handle>(
	&self,
	base: Handle,
	event_type: &StateEventType,
	state_key: &str,
) -> bool
where
	Handle: Into<Base<'a>> + Send,
{
	self.state_find_shortid(base.into(), event_type, state_key)
		.map(|found| found.flat_ok().is_some())
		.await
}

/// Returns one PDU from a selected state snapshot.
///
/// The event is selected by `(event_type, state_key)`. Short-ID and timeline
/// lookup failures are returned to the caller.
#[implement(super::Service)]
pub async fn state_get<'a, Handle>(
	&self,
	base: Handle,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Pdu>
where
	Handle: Into<Base<'a>> + Send,
{
	let event_id: OwnedEventId = self
		.state_get_id(base, event_type, state_key)
		.await?;

	self.services.timeline.get_pdu(&event_id).await
}

/// Returns one event ID from a selected state snapshot.
///
/// The state tuple's cell and its short event ID must both resolve.
#[implement(super::Service)]
pub async fn state_get_id<'a, Handle>(
	&self,
	base: Handle,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<OwnedEventId>
where
	Handle: Into<Base<'a>> + Send,
{
	let shorteventid = self
		.state_get_shortid(base, event_type, state_key)
		.await?;

	self.services
		.short
		.get_eventid_from_short(shorteventid)
		.await
}

/// Returns one short event ID from a selected state snapshot.
///
/// A manifold version is read by the `(event_type, state_key)` cell itself; a
/// legacy snapshot is searched for the tuple's short state key. An absent tuple
/// is returned as not found.
#[implement(super::Service)]
pub async fn state_get_shortid<'a, Handle>(
	&self,
	base: Handle,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<ShortEventId>
where
	Handle: Into<Base<'a>> + Send,
{
	let found = match &*self.base_route(base.into()).await? {
		| Route::Manifold(version) =>
			self.services
				.manifold
				.version_get(version, event_type, state_key)
				.await?,

		| Route::Legacy(shortstatehash) => {
			let shortstatekey = self
				.services
				.short
				.get_shortstatekey(event_type, state_key)
				.await?;

			self.state_shortid_at(*shortstatehash, shortstatekey)
				.await?
		},
	};

	found.ok_or_else(|| err!(Request(NotFound("Not found in room state"))))
}

/// Finds one short event ID in a selected state snapshot.
///
/// `None` when the snapshot does not hold the tuple. A legacy snapshot is not
/// loaded for a tuple whose state key was never registered. A failure while
/// resolving the base's route or reading the snapshot is an error.
#[implement(super::Service)]
async fn state_find_shortid(
	&self,
	base: Base<'_>,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let route = self.base_route(base).await?;
	let shortstatehash = match &*route {
		| Route::Legacy(shortstatehash) => *shortstatehash,
		| Route::Manifold(version) =>
			return self
				.services
				.manifold
				.version_get(version, event_type, state_key)
				.await,
	};

	let Some(shortstatekey) = self
		.services
		.short
		.get_shortstatekey(event_type, state_key)
		.await
		.present()?
	else {
		return Ok(None);
	};

	self.state_shortid_at(shortstatehash, shortstatekey)
		.await
}

/// Finds a short state key's event in a legacy snapshot.
///
/// Returns `None` when the snapshot does not hold the key; a failure loading
/// the snapshot is an error.
#[implement(super::Service)]
async fn state_shortid_at(
	&self,
	shortstatehash: ShortStateHash,
	shortstatekey: ShortStateKey,
) -> Result<Option<ShortEventId>> {
	let start = compress_state_event(shortstatekey, 0);
	let end = compress_state_event(shortstatekey, u64::MAX);

	self.load_full_state(shortstatehash)
		.map_ok(|full_state| {
			full_state
				.range(start..=end)
				.next()
				.copied()
				.map(parse_compressed_state_event)
				.map(at!(1))
		})
		.await
}

/// Streams resolvable events of one type from a state snapshot.
///
/// Snapshot, short-ID, and timeline lookup failures are skipped, so this is a
/// best-effort view rather than a completeness guarantee.
#[implement(super::Service)]
pub fn state_type_pdus<'a, Handle>(
	&'a self,
	base: Handle,
	event_type: &'a StateEventType,
) -> impl Stream<Item = impl Event> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.state_keys_with_ids(base, event_type)
		.ready_filter_map(Result::ok)
		.map(at!(1))
		.broad_filter_map(async |event_id: OwnedEventId| {
			self.services
				.timeline
				.get_pdu(&event_id)
				.await
				.ok()
		})
}

/// Streams state keys and event IDs for one type in a snapshot.
///
/// A failure to load the snapshot or to resolve an entry's short IDs is yielded
/// as an error beside the entries that resolved. The stream buffers the selected
/// short IDs before resolving event IDs in a batch, and yields the failures
/// known before that batch first.
#[implement(super::Service)]
pub fn state_keys_with_ids<'a, Handle>(
	&'a self,
	base: Handle,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<(StateKey, OwnedEventId)>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.state_keys_with_shortids(base, event_type)
		.try_unzip_partial()
		.map(|((state_keys, shorteventids), errors): Listing| {
			let entries = self
				.services
				.short
				.multi_get_eventid_from_short(shorteventids.into_iter().stream())
				.zip(state_keys.into_iter().stream())
				.map(|(event_id, state_key)| event_id.map(|event_id| (state_key, event_id)));

			errors
				.into_iter()
				.map(Err)
				.stream()
				.chain(entries)
		})
		.flatten_stream()
}

/// Streams state keys and short event IDs for one type in a snapshot.
///
/// A failure to resolve the base's route or to load the snapshot is yielded as
/// an error, as is each entry that cannot be read. A manifold version is read by
/// the type; a legacy snapshot is buffered whole and filtered, and an entry
/// whose state key cannot be resolved is an error there, since its type is then
/// unknown.
#[implement(super::Service)]
pub fn state_keys_with_shortids<'a, Handle>(
	&'a self,
	base: Handle,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<(StateKey, ShortEventId)>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |route: &Route| self.keys_with_shortids_on(route, event_type))
}

#[implement(super::Service)]
fn keys_with_shortids_on<'a>(
	&'a self,
	route: &Route,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<(StateKey, ShortEventId)>> + Send + use<'a> {
	match route {
		| Route::Manifold(version) => self
			.services
			.manifold
			.version_type(version, event_type)
			.left_stream(),

		| Route::Legacy(shortstatehash) => self
			.legacy_keys_with_shortids(*shortstatehash, event_type)
			.right_stream(),
	}
}

#[implement(super::Service)]
fn legacy_keys_with_shortids<'a>(
	&'a self,
	shortstatehash: ShortStateHash,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<(StateKey, ShortEventId)>> + Send + 'a {
	let of_type = move |((entry_type, state_key), shorteventid): (TypeStateKey, ShortEventId)| {
		let entry = entry_type
			.eq(event_type)
			.then_some((state_key, shorteventid));

		Ok(entry)
	};

	self.state_full_shortids(shortstatehash)
		.try_unzip()
		.map_ok(move |(shortstatekeys, shorteventids): (Vec<_>, Vec<_>)| {
			self.services
				.short
				.multi_get_statekey_from_short(shortstatekeys.into_iter().stream())
				.zip(shorteventids.into_iter().stream())
				.map(|(key, shorteventid)| key.map(|key| (key, shorteventid)))
				.ready_try_filter_map(of_type)
		})
		.try_flatten_stream()
}

/// Streams state keys for one event type in a snapshot.
///
/// Route, snapshot and state-key failures are skipped, so the stream is best
/// effort.
#[implement(super::Service)]
pub fn state_keys<'a, Handle>(
	&'a self,
	base: Handle,
	event_type: &'a StateEventType,
) -> impl Stream<Item = StateKey> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |route: &Route| self.keys_on(route, event_type).map(Ok))
		.ignore_err()
}

/// Streams one type's state keys on a route, without the entries' events.
///
/// The legacy arm resolves the snapshot's keys as they arrive; pairing them with
/// their events takes every short ID of the snapshot first.
#[implement(super::Service)]
fn keys_on<'a>(
	&'a self,
	route: &Route,
	event_type: &'a StateEventType,
) -> impl Stream<Item = StateKey> + Send + use<'a> {
	match route {
		| Route::Manifold(version) => self
			.services
			.manifold
			.version_type(version, event_type)
			.ready_filter_map(Result::ok)
			.map(at!(0))
			.left_stream(),

		| Route::Legacy(shortstatehash) => {
			let shortstatekeys = self
				.state_full_shortids(*shortstatehash)
				.ignore_err()
				.map(at!(0));

			self.services
				.short
				.multi_get_statekey_from_short(shortstatekeys)
				.ready_filter_map(Result::ok)
				.ready_filter_map(move |(entry_type, state_key)| {
					entry_type.eq(event_type).then_some(state_key)
				})
				.right_stream()
		},
	}
}

/// Streams state entries added between two snapshots.
///
/// Entries absent from the first hash and present in the second are returned.
/// Failure to load either snapshot produces an empty stream.
#[implement(super::Service)]
pub fn state_added(
	&self,
	shortstatehash: pair_of!(ShortStateHash),
) -> impl Stream<Item = (ShortStateKey, ShortEventId)> + Send + '_ {
	if shortstatehash.0 == shortstatehash.1 {
		return empty().left_stream();
	}

	let a = self.load_full_state(shortstatehash.0);
	let b = self.load_full_state(shortstatehash.1);
	try_join(a, b)
		.map_ok(|(a, b)| b.difference(&a).copied().collect::<Vec<_>>())
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
		.ignore_err()
		.map(parse_compressed_state_event)
		.right_stream()
}

/// Streams resolvable keyed events from a state snapshot.
///
/// Events without a state key and entries with failed short-ID or timeline
/// lookups are omitted by the underlying best-effort PDU stream.
#[implement(super::Service)]
pub fn state_full<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = (TypeStateKey, impl Event)> + Send + 'a
where
	Handle: Into<Base<'a>> + 'a,
{
	self.state_full_pdus(base).ready_filter_map(keyed)
}

/// Pairs a state event with its type and state key.
///
/// An event without a state key yields `None`.
pub(super) fn keyed<E: Event>(pdu: E) -> Option<(TypeStateKey, E)> {
	let key = pdu.kind().with_state_key(pdu.state_key()?);

	Some((key, pdu))
}

/// Streams every resolvable PDU from a state snapshot.
///
/// Snapshot, reverse-mapping, and timeline failures are silently skipped. Use
/// [`Self::view_full_pdus_strict`] over `StateView::from(shortstatehash)` when
/// completeness is required.
#[implement(super::Service)]
pub fn state_full_pdus<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = impl Event> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.full_pdus(self.state_full_shorteventids(base))
}

/// Resolves a snapshot's short event IDs to their PDUs.
///
/// An entry that fails to load, or whose event ID or PDU cannot be read,
/// contributes nothing and the stream goes on.
#[implement(super::Service)]
pub(super) fn full_pdus<'a, Ids>(&'a self, ids: Ids) -> impl Stream<Item = Pdu> + Send + 'a
where
	Ids: Stream<Item = Result<ShortEventId>> + Send + 'a,
{
	self.services
		.short
		.multi_get_eventid_from_short(ids.ignore_err())
		.ready_filter_map(Result::ok)
		.broad_filter_map(async |event_id: OwnedEventId| {
			self.services
				.timeline
				.get_pdu(&event_id)
				.await
				.ok()
		})
}

/// Streams short state keys and resolvable event IDs from a snapshot.
///
/// Snapshot and reverse-mapping failures are skipped, so this best-effort
/// stream can be partial. Use [`Self::state_full_ids_strict`] for completeness.
#[implement(super::Service)]
pub fn state_full_ids(
	&self,
	shortstatehash: ShortStateHash,
) -> impl Stream<Item = (ShortStateKey, OwnedEventId)> + Send + '_ {
	self.state_full_shortids(shortstatehash)
		.ignore_err()
		.unzip()
		.map(|(shortstatekeys, shorteventids): (Vec<_>, Vec<_>)| {
			self.services
				.short
				.multi_get_eventid_from_short(shorteventids.into_iter().stream())
				.zip(shortstatekeys.into_iter().stream())
				.ready_filter_map(|(eid, ssk)| eid.ok().map(|eid| (ssk, eid)))
		})
		.flatten_stream()
}

/// Streams a complete short-state-key to event-ID map for a snapshot.
///
/// Snapshot and reverse-mapping failures are returned without yielding a
/// partial map.
#[implement(super::Service)]
pub fn state_full_ids_strict(
	&self,
	shortstatehash: ShortStateHash,
) -> impl Stream<Item = Result<(ShortStateKey, OwnedEventId)>> + Send + '_ {
	self.full_ids_complete(self.state_full_shortids(shortstatehash))
		.map_ok(Vec::into_iter)
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
}

/// Loads a complete short-state-key to event-ID map for a snapshot.
///
/// Snapshot and reverse-mapping failures are returned instead of a partial
/// map. Pairs keep the snapshot's order; [`Self::state_full_ids_strict`]
/// streams the same pairs.
#[implement(super::Service)]
pub async fn state_full_ids_complete(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<Vec<(ShortStateKey, OwnedEventId)>> {
	self.full_ids_complete(self.state_full_shortids(shortstatehash))
		.await
}

/// Resolves a snapshot's pairs to a complete short-state-key to event-ID map.
///
/// The first failure is returned instead of a partial map. Pairs keep their
/// input order.
#[implement(super::Service)]
async fn full_ids_complete<Pairs>(
	&self,
	pairs: Pairs,
) -> Result<Vec<(ShortStateKey, OwnedEventId)>>
where
	Pairs: Stream<Item = Result<(ShortStateKey, ShortEventId)>> + Send,
{
	pairs
		.try_unzip()
		.and_then(async move |(shortstatekeys, shorteventids): (Vec<_>, Vec<_>)| {
			self.services
				.short
				.multi_get_eventid_from_short(shorteventids.into_iter().stream())
				.zip(shortstatekeys.into_iter().stream())
				.map(|(event_id, shortstatekey)| {
					event_id.map(|event_id| (shortstatekey, event_id))
				})
				.try_collect()
				.await
		})
		.await
}

/// Resolves every short event ID of a snapshot to its event ID.
///
/// The whole input is read before the first lookup, so a failed entry or lookup
/// is returned instead of a partial list. Event IDs keep their input order.
#[implement(super::Service)]
pub(super) fn ids_complete<'a, Ids>(
	&'a self,
	ids: Ids,
) -> impl Future<Output = Result<EventIds>> + Send + 'a
where
	Ids: Stream<Item = Result<ShortEventId>> + Send + 'a,
{
	// One chain holds the stream once, where an async body would hold it twice.
	ids.try_collect()
		.and_then(|shorteventids: Vec<_>| {
			self.services
				.short
				.multi_get_eventid_from_short(shorteventids.into_iter().stream())
				.try_collect()
		})
		.map_ok(Vec::into_iter)
}

/// Streams the resolvable event IDs of a snapshot, in its order.
///
/// Best effort, as [`Self::state_full_ids`] is: a snapshot that fails to load
/// yields nothing (a debug build panics on it, as `ignore_err` does), and an
/// entry whose event ID does not resolve is skipped.
#[implement(super::Service)]
pub fn state_full_event_ids<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = OwnedEventId> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	let shorteventids = self.state_full_shorteventids(base).ignore_err();

	self.services
		.short
		.multi_get_eventid_from_short(shorteventids)
		.ready_filter_map(Result::ok)
}

/// Streams the resolvable event IDs of a snapshot without the member events
/// `omit` selects.
///
/// Best effort, as [`Self::state_full_event_ids`] is. Each member cell whose
/// state key is a user ID `omit` selects removes one occurrence of its event, so
/// an entry whose key does not resolve stays even when an omitted cell names the
/// same event. The base's route is resolved once for both of its reads.
#[implement(super::Service)]
pub fn state_full_event_ids_omitting_members<'a, Handle, Omit>(
	&'a self,
	base: Handle,
	omit: Omit,
) -> impl Stream<Item = OwnedEventId> + Send + 'a
where
	Handle: Into<Base<'a>>,
	Omit: Fn(&UserId) -> bool + Send + 'a,
{
	let kept = self.routed(base.into(), move |route: &Route| {
		let route_of_all = route.clone(); // outlives the borrow, for the read after the fold
		let surviving =
			move |omitted| surviving(self.shorteventids_on(&route_of_all).ignore_err(), omitted);

		self.keys_with_shortids_on(route, &StateEventType::RoomMember)
			.ready_filter_map(Result::ok)
			.ready_filter(move |(state_key, _)| {
				<&UserId>::try_from(state_key.as_str()).is_ok_and(&omit)
			})
			.map(at!(1))
			.ready_fold_default(count_omitted)
			.map(surviving)
			.flatten_stream()
			.map(Ok)
	});

	self.services
		.short
		.multi_get_eventid_from_short(kept.ignore_err())
		.ready_filter_map(Result::ok)
}

fn surviving<Entries>(
	entries: Entries,
	omitted: Omitted,
) -> impl Stream<Item = ShortEventId> + Send
where
	Entries: Stream<Item = ShortEventId> + Send,
{
	entries
		.ready_scan(omitted, |omitted, shorteventid| Some(take_kept(omitted, shorteventid)))
		.ready_filter_map(identity)
}

/// Keeps an entry unless an omitted occurrence of its event remains, which the
/// entry then uses up.
fn take_kept(omitted: &mut Omitted, shorteventid: ShortEventId) -> Option<ShortEventId> {
	let Some(count) = omitted
		.get_mut(&shorteventid)
		.filter(|count| **count > 0)
	else {
		return Some(shorteventid);
	};

	*count = count.saturating_sub(1);
	None
}

/// Counts one more omitted occurrence of an event.
fn count_omitted(mut omitted: Omitted, shorteventid: ShortEventId) -> Omitted {
	omitted
		.entry(shorteventid)
		.and_modify(|count| *count = count.saturating_add(1))
		.or_insert(1);

	omitted
}

/// Streams every entry's short event ID in a snapshot, in its order.
///
/// A route that does not resolve, or a snapshot that fails to load, is one error
/// item, and a manifold row that does not decode is an error item of its own. No
/// legacy entry's state key is resolved.
#[implement(super::Service)]
pub fn state_full_shorteventids<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = Result<ShortEventId>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |route: &Route| self.shorteventids_on(route))
}

#[implement(super::Service)]
fn shorteventids_on<'a>(
	&'a self,
	route: &Route,
) -> impl Stream<Item = Result<ShortEventId>> + Send + use<'a> {
	match route {
		| Route::Manifold(version) => self
			.services
			.manifold
			.version_full(version)
			.map_ok(at!(1))
			.left_stream(),

		| Route::Legacy(shortstatehash) => self
			.state_full_shortids(*shortstatehash)
			.map_ok(at!(1))
			.right_stream(),
	}
}

/// Streams every compressed `(short state key, short event ID)` pair.
///
/// A snapshot-load failure is yielded as an error. Once loaded, the immutable
/// compressed state is copied into the stream without further lookups.
#[implement(super::Service)]
pub fn state_full_shortids(
	&self,
	shortstatehash: ShortStateHash,
) -> impl Stream<Item = Result<(ShortStateKey, ShortEventId)>> + Send + '_ {
	self.load_full_state(shortstatehash)
		.map_ok(|full_state| {
			full_state
				.deref()
				.iter()
				.copied()
				.map(parse_compressed_state_event)
				.collect()
		})
		.map_ok(Vec::into_iter)
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
}

/// Loads every entry of a state beside its key, with event IDs resolved.
///
/// The whole state is read before the event IDs are looked up. Entries keep the
/// state's order.
///
/// # Errors
///
/// A state that fails to load, a key that does not resolve, and an event ID that
/// does not resolve each fail the read, with no partial list.
#[implement(super::Service)]
pub async fn state_full_keyed_complete<'a, Handle>(
	&'a self,
	base: Handle,
) -> Result<Vec<(TypeStateKey, OwnedEventId)>>
where
	Handle: Into<Base<'a>> + Send,
{
	self.state_full_keyed(base)
		.ready_and_then(require_key)
		.try_unzip()
		.and_then(|(keys, shorteventids): (Vec<_>, Vec<_>)| {
			self.services
				.short
				.multi_get_eventid_from_short(shorteventids.into_iter().stream())
				.zip(keys.into_iter().stream())
				.map(|(event_id, key)| event_id.map(|event_id| (key, event_id)))
				.try_collect()
		})
		.await
}

fn require_key((key, shorteventid): KeyedEntry) -> Result<(TypeStateKey, ShortEventId)> {
	key.map(|key| (key, shorteventid)).ok_or_else(|| {
		err!(Database("State key of short event {shorteventid} does not resolve."))
	})
}

/// Streams every entry of a snapshot beside its key, in the snapshot's order.
///
/// A route that does not resolve, or a snapshot that fails to load, is one
/// error, and a manifold row that does not decode is an error in its cell's
/// place. A legacy key whose reverse mapping fails is `None` beside its event,
/// never dropped, so the caller chooses its disposition.
#[implement(super::Service)]
pub fn state_full_keyed<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = Result<KeyedEntry>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |route: &Route| self.keyed_on(route))
}

#[implement(super::Service)]
pub(super) fn keyed_on<'a>(
	&'a self,
	route: &Route,
) -> impl Stream<Item = Result<KeyedEntry>> + Send + use<'a> {
	match route {
		| Route::Manifold(version) => self
			.services
			.manifold
			.version_full(version)
			.map_ok(|(key, shorteventid)| (Some(key), shorteventid))
			.left_stream(),

		| Route::Legacy(shortstatehash) => self
			.load_full_state(*shortstatehash)
			.map_ok(|full_state| {
				self.keyed_batches(batches(full_state, automatic_amplification()))
					.map(Ok)
			})
			.try_flatten_stream()
			.right_stream(),
	}
}

/// Resolves each batch's state keys in one read, keeping a key that does not
/// resolve as `None`.
#[implement(super::Service)]
pub(super) fn keyed_batches<'a, Batches>(
	&'a self,
	batches: Batches,
) -> impl Stream<Item = KeyedEntry> + Send + 'a
where
	Batches: Stream<Item = Batch> + Send + 'a,
{
	let resolve = |batch: Batch| {
		let shortstatekeys: Vec<_> = batch.iter().map(at!(0)).collect();

		self.services
			.short
			.multi_get_statekey_from_short(shortstatekeys.into_iter().stream())
			.map(Result::ok)
			.zip(batch.into_iter().map(at!(1)).stream())
	};

	batches.flat_map(resolve)
}

/// Copies a snapshot's entries out `len` at a time, one batch per pull, so a
/// reader never holds a copy of the whole snapshot.
///
/// Each batch resumes the set's ordered range after the last entry of the one
/// before.
fn batches(full_state: Arc<CompressedState>, len: usize) -> impl Stream<Item = Batch> + Send {
	unfold(Unbounded, move |from: Bound<CompressedStateEvent>| {
		let batch: Batch = full_state
			.range((from, Unbounded))
			.take(len)
			.copied()
			.map(parse_compressed_state_event)
			.collect();

		let next = batch.last().map(resume_after);

		ready(next.map(|next| (batch, next)))
	})
}

fn resume_after(
	&(shortstatekey, shorteventid): &(ShortStateKey, ShortEventId),
) -> Bound<CompressedStateEvent> {
	Excluded(compress_state_event(shortstatekey, shorteventid))
}

#[implement(super::Service)]
#[tracing::instrument(name = "load", level = "debug", skip(self))]
async fn load_full_state(&self, shortstatehash: ShortStateHash) -> Result<Arc<CompressedState>> {
	self.services
		.state_compressor
		.load_shortstatehash_info(shortstatehash)
		.map_err(|e| err!(Database("Missing state IDs: {e}")))
		.map_ok(|vec| {
			vec.last()
				.expect("at least one layer")
				.full_state
				.clone()
		})
		.await
}
