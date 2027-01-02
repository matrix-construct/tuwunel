//! Reads events and short IDs from a historical room-state snapshot.
//!
//! A read takes a state handle, or the version a request already resolved it to,
//! and a handle without a version is an error to a strict read.
//!
//! Strict streams preserve snapshot and reverse-mapping errors, and the listings
//! of one type's state keys with their IDs yield each failure beside the entries
//! that resolved. The remaining collection streams are intentionally best effort
//! and omit unresolved entries.

#[cfg(test)]
mod tests;

use std::vec::IntoIter;

use futures::{
	FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt, stream::TryReadyChunksError,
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
	Err, Error, Result, at, err, implement,
	utils::{
		result::FlatOk,
		stream::{
			BroadbandExt, IterStream, ReadyExt, TryIgnore, TryTools, WidebandExt,
			automatic_amplification,
		},
	},
};
use tuwunel_matrix::{Event, EventTypeExt, Pdu, StateKey, TypeStateKey};

use super::Base;
use crate::rooms::{manifold::Version, short::ShortEventId, timeline::Mapped};

type Listing = ((Vec<StateKey>, Vec<ShortEventId>), Vec<Error>);

type EventIds = IntoIter<OwnedEventId>;

/// An entry of one event type, which its read names.
pub(super) type TypeEntry = (StateKey, ShortEventId);

pub(super) type KeyedEntry = (TypeStateKey, ShortEventId);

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

/// Reads whether a member event joins its user.
///
/// Content that does not deserialize is not a join.
///
/// # Errors
///
/// A failed read, or an event that is missing or damaged: a state that names it
/// holds it, so its absence is no answer.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip(self))]
pub async fn try_event_joined(&self, shorteventid: ShortEventId) -> Result<bool> {
	let joins = |content: RoomMemberEventContent| content.membership == MembershipState::Join;

	self.services
		.timeline
		.get_checked_short(shorteventid)
		.await?
		.map(|event: Pdu| event.get_content().is_ok_and(joins))
		.map_err(|unread| {
			err!(Database("Member event with short ID {shorteventid} not read: {unread:?}."))
		})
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
/// Missing or invalid history-visibility state is [`HistoryVisibility::Shared`],
/// as the spec directs, and so is one that cannot be read.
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
/// A base without a version, or a failure to resolve it or to read the cell, is
/// treated as absence.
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
/// The state is read by the `(event_type, state_key)` cell itself. An absent
/// tuple is returned as not found, and a handle without a version as a database
/// error.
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
	self.state_find_shortid(base.into(), event_type, state_key)
		.await?
		.ok_or_else(|| err!(Request(NotFound("Not found in room state"))))
}

/// Finds one short event ID in a selected state snapshot.
///
/// `None` when the state does not hold the tuple. A base without a version, or a
/// failure while resolving it or reading the cell, is an error.
#[implement(super::Service)]
async fn state_find_shortid(
	&self,
	base: Base<'_>,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let version = self.base_route(base).await?;

	self.services
		.manifold
		.version_get(&version, event_type, state_key)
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
	self.type_pdus(self.state_keys_with_shortids(base, event_type))
}

/// Resolves the short event IDs of one type's entries to their PDUs.
///
/// An entry that fails to load, or whose event ID or PDU cannot be read,
/// contributes nothing and the stream goes on. The PDUs keep the entries' order,
/// so which ones a caller takes first does not depend on which lookup ends first.
#[implement(super::Service)]
pub(super) fn type_pdus<'a, Entries>(
	&'a self,
	entries: Entries,
) -> impl Stream<Item = Pdu> + Send + 'a
where
	Entries: Stream<Item = Result<TypeEntry>> + Send + 'a,
{
	let shorteventids = entries.ready_filter_map(Result::ok).map(at!(1));

	self.resolvable(shorteventids)
		.wide_filter_map(async |event_id: OwnedEventId| {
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
	self.keys_with_ids(self.state_keys_with_shortids(base, event_type))
}

/// Resolves the short event IDs of one type's entries, each beside its state
/// key.
///
/// The entries are read whole before the first lookup. Those that failed to load
/// are yielded first, then the others in their order, each with its event ID or
/// the error of its lookup.
#[implement(super::Service)]
pub(super) fn keys_with_ids<'a, Entries>(
	&'a self,
	entries: Entries,
) -> impl Stream<Item = Result<(StateKey, OwnedEventId)>> + Send + 'a
where
	Entries: Stream<Item = Result<TypeEntry>> + Send + 'a,
{
	entries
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
/// A base that does not resolve to a version is yielded as an error, and so is
/// each entry that cannot be read. The read visits the requested type alone, so
/// damage to another type cannot interrupt it.
#[implement(super::Service)]
pub fn state_keys_with_shortids<'a, Handle>(
	&'a self,
	base: Handle,
	event_type: &'a StateEventType,
) -> impl Stream<Item = Result<TypeEntry>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |version: &Version| {
		self.services
			.manifold
			.version_type(version, event_type)
	})
}

/// Streams state keys for one event type in a snapshot.
///
/// A failed resolution or entry is skipped, and a handle without a version has no
/// keys, so the stream is best effort.
#[implement(super::Service)]
pub fn state_keys<'a, Handle>(
	&'a self,
	base: Handle,
	event_type: &'a StateEventType,
) -> impl Stream<Item = StateKey> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	keys(self.state_keys_with_shortids(base, event_type))
}

/// Takes the state keys of one type's entries.
///
/// An entry that failed to load is skipped, so the listing is best effort.
pub(super) fn keys<Entries>(entries: Entries) -> impl Stream<Item = StateKey> + Send
where
	Entries: Stream<Item = Result<TypeEntry>> + Send,
{
	entries.ready_filter_map(Result::ok).map(at!(0))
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
/// Reverse-mapping and timeline failures are silently skipped, and so are snapshot
/// failures outside a debug build, which panics on one as `ignore_err` does. Use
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
/// An entry that fails to load contributes nothing (a debug build panics on it, as
/// `ignore_err` does), nor does one whose event ID or PDU cannot be read, and the
/// stream goes on.
#[implement(super::Service)]
pub(super) fn full_pdus<'a, Ids>(&'a self, ids: Ids) -> impl Stream<Item = Pdu> + Send + 'a
where
	Ids: Stream<Item = Result<ShortEventId>> + Send + 'a,
{
	self.resolvable(ids.ignore_err())
		.broad_filter_map(async |event_id: OwnedEventId| {
			self.services
				.timeline
				.get_pdu(&event_id)
				.await
				.ok()
		})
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

/// Streams the resolvable event IDs of a snapshot, in the order of
/// [`Self::state_full_keyed`].
///
/// Best effort: a snapshot that fails to load yields nothing (a debug build
/// panics on it, as `ignore_err` does), and an entry whose event ID does not
/// resolve is skipped.
#[implement(super::Service)]
pub fn state_full_event_ids<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = OwnedEventId> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.resolvable(self.state_full_shorteventids(base).ignore_err())
}

/// Streams the resolvable event IDs of a snapshot without the member events
/// `omit` selects.
///
/// Best effort, as [`Self::state_full_event_ids`] is. Each member cell whose
/// state key is a user ID `omit` selects is left out by its key, so an entry of
/// another cell stays even when an omitted one names the same event.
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
	let kept = self
		.state_full_keyed(base)
		.ignore_err()
		.ready_filter(move |((event_type, state_key), _)| {
			let member = event_type == &StateEventType::RoomMember;
			let omitted = member && <&UserId>::try_from(state_key.as_str()).is_ok_and(&omit);

			!omitted
		})
		.map(at!(1));

	self.resolvable(kept)
}

/// Resolves short event IDs in batches, in their order.
///
/// Best effort: one that names no event is skipped.
#[implement(super::Service)]
fn resolvable<'a, Ids>(&'a self, ids: Ids) -> impl Stream<Item = OwnedEventId> + Send + 'a
where
	Ids: Stream<Item = ShortEventId> + Send + 'a,
{
	self.services
		.short
		.multi_get_eventid_from_short(ids)
		.ready_filter_map(Result::ok)
}

/// Streams every entry's short event ID in a snapshot, in the order of
/// [`Self::state_full_keyed`].
///
/// A base that does not resolve to a version is one error item, and a row that
/// does not decode is an error item of its own.
#[implement(super::Service)]
pub fn state_full_shorteventids<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = Result<ShortEventId>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |version: &Version| self.shorteventids_on(version))
}

#[implement(super::Service)]
fn shorteventids_on<'a>(
	&'a self,
	version: &Version,
) -> impl Stream<Item = Result<ShortEventId>> + Send + use<'a> {
	self.keyed_on(version).map_ok(at!(1))
}

/// Loads every entry of a state beside its key, with event IDs resolved.
///
/// The whole state is read before the event IDs are looked up. Entries follow the
/// order of [`Self::state_full_keyed`].
///
/// # Errors
///
/// A state that fails to load and an event ID that does not resolve each fail the
/// read, with no partial list.
#[implement(super::Service)]
pub async fn state_full_keyed_complete<'a, Handle>(
	&'a self,
	base: Handle,
) -> Result<Vec<(TypeStateKey, OwnedEventId)>>
where
	Handle: Into<Base<'a>> + Send,
{
	self.state_full_keyed(base)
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

/// Streams the entries of a state whose event IDs resolve, each beside its key.
///
/// A row that does not read is an error, so a caller that writes what it derives
/// never takes the rows that did read for the whole state. An entry whose event ID
/// does not resolve is left out. A base that does not resolve to a version is the
/// stream's one error.
#[implement(super::Service)]
pub fn state_full_keyed_resolvable<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = Result<(TypeStateKey, OwnedEventId)>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.state_full_keyed(base)
		.boxed() // symbol length
		.try_ready_chunks(automatic_amplification())
		.map_err(|TryReadyChunksError(_, error)| error)
		.map_ok(|batch| self.batch_ids(batch).map(Ok))
		.try_flatten()
}

/// Streams every entry of a snapshot beside its key.
///
/// The entries come in the order of the rows read, in which a room's current state
/// places a state key before its extensions and any other state places it after
/// them. A base that does not resolve to a version is one error, and a row that
/// does not decode is an error of its own.
#[implement(super::Service)]
pub fn state_full_keyed<'a, Handle>(
	&'a self,
	base: Handle,
) -> impl Stream<Item = Result<KeyedEntry>> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	self.routed(base.into(), |version: &Version| self.keyed_on(version))
}

#[implement(super::Service)]
pub(super) fn keyed_on<'a>(
	&'a self,
	version: &Version,
) -> impl Stream<Item = Result<KeyedEntry>> + Send + use<'a> {
	self.services
		.manifold
		.version_full_current(version)
}
