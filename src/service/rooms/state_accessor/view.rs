//! Reads the state after an event without storing it.
//!
//! A view is a stored snapshot, or an event's own snapshot with the event's
//! state cell set to the event. Every read applies the cell itself, so a read
//! neither writes nor allocates a short ID, and a read-only store answers the
//! same.

#[cfg(test)]
mod tests;

use std::fmt::{self, Display, Formatter};

use futures::{FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{
	Err, Result, at, err, implement,
	utils::{
		result::NotFound,
		stream::{
			IterStream, ReadyExt, TryBroadbandExt, TryIgnore, TryReadyExt,
			automatic_amplification,
		},
	},
};
use tuwunel_matrix::{Event, EventTypeExt, Pdu, TypeStateKey};

use super::{
	Base, Resolved, Route,
	state::{KeyedEntry, keyed},
};
use crate::rooms::short::{ShortEventId, ShortStateHash, ShortStateKey};

/// The state a read selects.
///
/// Without a cell the base is the state itself. With one, equal bases do not
/// make equal states, so views compare by both; the route is the base's own, so
/// whether a view carries it makes no difference.
#[derive(Clone, Debug)]
pub struct StateView {
	/// The stored snapshot; with a cell, `base before P`, the state before the
	/// event P whose cell it sets.
	///
	/// It has its route when the read that built the view resolved it.
	base: Resolved,

	/// The event's own state cell, set to the event.
	cell: Option<Cell>,
}

/// An event's state cell, in logical terms.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Cell {
	key: TypeStateKey,

	event_id: OwnedEventId,

	/// The key's short ID when one was ever allocated; a read never allocates.
	shortstatekey: Option<ShortStateKey>,
}

impl From<ShortStateHash> for StateView {
	#[inline]
	fn from(base: ShortStateHash) -> Self { Self { base: base.into(), cell: None } }
}

impl PartialEq for StateView {
	fn eq(&self, other: &Self) -> bool { self.base() == other.base() && self.cell == other.cell }
}

impl Eq for StateView {}

impl Display for StateView {
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		match &self.cell {
			| None => write!(f, "{}", self.base()),
			| Some(cell) => write!(f, "{} before {}", self.base(), cell.event_id),
		}
	}
}

/// Returns the state after an event: its own snapshot with its cell set to it.
///
/// This is the event's intrinsic state, not necessarily what the room
/// installed after it. An event without a recorded snapshot is not found, and
/// a non-state event's view is its snapshot. Building the view reads the
/// event's snapshot association, that snapshot's route, and its key's short ID,
/// without loading the snapshot or writing anything; a key never interned has
/// none. The view keeps the route, so its reads do not resolve it again.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		event_id = %event.event_id(),
	),
)]
pub async fn state_after_event<E: Event>(&self, event: &E) -> Result<StateView> {
	let event_id = event.event_id();
	let shortstatehash = self
		.services
		.state
		.pdu_shortstatehash(event_id)
		.await?;

	let route = self.route(shortstatehash).map_ok(Some).await?;

	let base = Resolved { shortstatehash, route };
	let Some(state_key) = event.state_key() else {
		return Ok(StateView { base, cell: None });
	};

	let key = event.kind().with_state_key(state_key);
	let shortstatekey = self
		.services
		.short
		.get_shortstatekey(&key.0, &key.1)
		.await
		.optional()?;

	let event_id = event_id.to_owned();
	let cell = Some(Cell { key, event_id, shortstatekey });

	Ok(StateView { base, cell })
}

/// Returns the state after an event, from the snapshot the caller read for it.
///
/// The write path's form of [`Self::state_after_event`]: what it derives is
/// saved, so the cell's key is interned rather than looked up. The base's route
/// is left unresolved: the write path reads nothing through the view.
///
/// # Errors
///
/// Returns an error when the cell's state key mapping cannot be read.
#[implement(super::Service)]
pub async fn state_after_event_interned<E: Event>(
	&self,
	base: ShortStateHash,
	event: &E,
) -> Result<StateView> {
	let Some(state_key) = event.state_key() else {
		return Ok(base.into());
	};

	let key = event.kind().with_state_key(state_key);
	let shortstatekey = self
		.services
		.short
		.get_or_create_shortstatekey(&key.0, &key.1)
		.await?;

	let event_id = event.event_id().to_owned();
	let cell = Cell {
		key,
		event_id,
		shortstatekey: Some(shortstatekey),
	};

	Ok(StateView { base: base.into(), cell: Some(cell) })
}

/// The stored snapshot the view starts from.
///
/// Two views can share a base and still select different states, by their
/// cells.
#[implement(StateView)]
#[inline]
#[must_use]
pub fn base(&self) -> ShortStateHash { self.base.shortstatehash }

/// Sets the view's cell in its base's short entries.
///
/// The caller passes the entries of the view's base. A map replaces the base's
/// holder of the cell's key; a list gets the cell last, after that holder. A
/// cell whose key was never interned, which only a read's view holds, adds
/// nothing.
#[implement(StateView)]
#[must_use]
pub fn apply_to_short_state<State>(self, mut state: State) -> State
where
	State: Extend<(ShortStateKey, OwnedEventId)>,
{
	state.extend(
		self.cell
			.and_then(|cell| Some((cell.shortstatekey?, cell.event_id))),
	);

	state
}

/// Sets the view's cell in its base's entries, by the cell's key.
///
/// The caller passes the entries of the view's base. A map replaces the base's
/// holder of the cell's key; a list gets the cell last, after that holder.
#[implement(StateView)]
#[must_use]
pub fn apply_to_state<State>(self, mut state: State) -> State
where
	State: Extend<(TypeStateKey, OwnedEventId)>,
{
	state.extend(self.cell.map(|cell| (cell.key, cell.event_id)));

	state
}

/// Checks that a view's base is a state of the room.
///
/// The base must hold the room's own create event, which every state before a
/// member event does; today's snapshots record no room of their own.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn check_view_room(&self, view: &StateView, room_id: &RoomId) -> Result {
	let create = self
		.state_get(&view.base, &StateEventType::RoomCreate, "")
		.map_err(|e| err!(Database("State {view} has no readable create event: {e}")))
		.await?;

	if create.room_id() != room_id {
		return Err!(Database("State {view} is not a state of {room_id}"));
	}

	Ok(())
}

/// Returns one PDU from a view.
///
/// The cell's own key reads the event without loading the base, and any other
/// key reads the base as [`Self::state_get`] does.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn view_get(
	&self,
	view: &StateView,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Pdu> {
	match &view.cell {
		| Some(cell) if cell.key.0 == *event_type && cell.key.1.as_str() == state_key =>
			self.services
				.timeline
				.get_pdu(&cell.event_id)
				.await,
		| _ =>
			self.state_get(&view.base, event_type, state_key)
				.await,
	}
}

/// Resolves a view's route, for a caller that reads the view more than once.
///
/// A view that carries a route keeps it. After a failed resolution the view
/// carries none, so each read resolves for itself and fails as it would alone.
#[implement(super::Service)]
pub async fn route_view(&self, view: StateView) -> StateView {
	if view.base.route.is_some() {
		return view;
	}

	let base = self.resolve(view.base()).await;

	StateView { base, ..view }
}

/// Streams resolvable keyed events from a view.
///
/// Best effort, as [`Self::state_full`] is.
#[implement(super::Service)]
pub fn view_full(
	&self,
	view: StateView,
) -> impl Stream<Item = (TypeStateKey, impl Event)> + Send + '_ {
	self.view_full_pdus(view).ready_filter_map(keyed)
}

/// Streams every resolvable PDU of a view.
///
/// Best effort, as [`Self::state_full_pdus`] is: the cell's event is omitted
/// when it cannot be read, like any other entry.
#[implement(super::Service)]
pub fn view_full_pdus(&self, view: StateView) -> impl Stream<Item = impl Event> + Send + '_ {
	let shorteventids = self.view_shorteventids(&view);
	let event_id = view.cell.map(|cell| cell.event_id);

	self.full_pdus(shorteventids)
		.chain(self.cell_pdu(event_id))
}

/// Streams every PDU of a view while preserving errors.
///
/// Strict, as [`Self::state_full_ids_strict`] is, except that the entry the
/// cell replaces leaves before its lookups, which then cannot fail the read. A
/// row that does not decode still does, even the replaced one.
#[implement(super::Service)]
pub fn view_full_pdus_strict(
	&self,
	view: StateView,
) -> impl Stream<Item = Result<impl Event>> + Send + '_ {
	let base = self
		.ids_complete(self.view_shorteventids(&view))
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
		.broad_and_then(async |event_id| self.services.timeline.get_pdu(&event_id).await);

	let cell = view.cell.into_iter().stream().then(async |cell| {
		self.services
			.timeline
			.get_pdu(&cell.event_id)
			.await
	});

	base.chain(cell)
}

/// Streams the keys and resolvable event IDs of a view.
///
/// Best effort, as [`Self::state_full_ids`] is. The keys are logical because
/// the cell's key may have no short ID.
#[implement(super::Service)]
pub fn view_full_keyed_ids(
	&self,
	view: StateView,
) -> impl Stream<Item = (TypeStateKey, OwnedEventId)> + Send + '_ {
	let kept = self
		.view_keyed(&view)
		.ignore_err()
		.ready_filter_map(|(key, shorteventid)| Some((key?, shorteventid)))
		.boxed(); // symbol length

	let cell = view.cell.map(|cell| (cell.key, cell.event_id));

	self.keyed_ids(kept)
		.chain(cell.into_iter().stream())
}

/// Streams the entries of a view's base beside their keys, without the one its
/// cell replaces.
///
/// A legacy read drops the replaced short key before it looks up any reverse
/// mapping, so a mapping that names another key cannot keep the entry.
#[implement(super::Service)]
fn view_keyed<'a>(
	&'a self,
	view: &StateView,
) -> impl Stream<Item = Result<KeyedEntry>> + Send + use<'a> {
	let shortstatekey = view.replaced();
	let replaced = view.cell.as_ref().map(|cell| cell.key.clone());

	self.routed(Base::from(&view.base), move |route: &Route| match route {
		| Route::Manifold(_) => self
			.keyed_on(route)
			.ready_try_filter(move |(key, _)| *key != replaced)
			.left_stream(),

		| Route::Legacy(shortstatehash) => {
			let batches = self
				.state_full_shortids(*shortstatehash)
				.ready_try_filter(move |(entry, _)| shortstatekey != Some(*entry))
				.ignore_err()
				.ready_chunks(automatic_amplification());

			self.keyed_batches(batches).map(Ok).right_stream()
		},
	})
}

/// Resolves the event IDs of keyed entries in batches.
///
/// An entry whose event ID does not resolve is dropped.
#[implement(super::Service)]
fn keyed_ids<'a, Entries>(
	&'a self,
	entries: Entries,
) -> impl Stream<Item = (TypeStateKey, OwnedEventId)> + Send + 'a
where
	Entries: Stream<Item = (TypeStateKey, ShortEventId)> + Send + 'a,
{
	let resolve = |batch: Vec<(TypeStateKey, ShortEventId)>| {
		let shorteventids: Vec<_> = batch.iter().map(at!(1)).collect();

		self.services
			.short
			.multi_get_eventid_from_short(shorteventids.into_iter().stream())
			.zip(batch.into_iter().map(at!(0)).stream())
			.ready_filter_map(|(event_id, key)| Some((key, event_id.ok()?)))
	};

	entries
		.ready_chunks(automatic_amplification())
		.flat_map(resolve)
}

/// Applies a view's cell to the PDUs of its complete base.
///
/// For a consumer that selected the base's whole state itself: the base's
/// holder of the cell's key is dropped and the cell's event added once. The
/// view's own reads drop that holder earlier, before any lookup on it. When
/// the cell's event cannot be read, the holder is still dropped and nothing
/// takes its place.
#[implement(super::Service)]
pub fn view_apply<'a, Pdus>(
	&'a self,
	view: StateView,
	base: Pdus,
) -> impl Stream<Item = Pdu> + Send + 'a
where
	Pdus: Stream<Item = Pdu> + Send + 'a,
{
	let (key, event_id) = view
		.cell
		.map(|cell| (cell.key, cell.event_id))
		.unzip();

	base.ready_filter(move |pdu| key.as_ref().is_none_or(|key| !replaces(key, pdu)))
		.chain(self.cell_pdu(event_id))
}

/// Streams the cell's event, when there is a cell.
///
/// An event that cannot be read yields nothing.
#[implement(super::Service)]
fn cell_pdu(&self, event_id: Option<OwnedEventId>) -> impl Stream<Item = Pdu> + Send + '_ {
	event_id
		.into_iter()
		.stream()
		.filter_map(async |event_id| {
			self.services
				.timeline
				.get_pdu(&event_id)
				.map(Result::ok)
				.await
		})
}

/// Streams the short event IDs of a view's base, without the one its cell
/// replaces.
///
/// The replaced entry leaves before any lookup that could fail on it: by its
/// short key in a legacy snapshot, and by its logical key in a manifold version.
#[implement(super::Service)]
fn view_shorteventids<'a>(
	&'a self,
	view: &StateView,
) -> impl Stream<Item = Result<ShortEventId>> + Send + use<'a> {
	let shortstatekey = view.replaced();
	let key = view.cell.as_ref().map(|cell| cell.key.clone());

	self.routed(Base::from(&view.base), move |route: &Route| match route {
		| Route::Manifold(version) => self
			.services
			.manifold
			.version_full(version)
			.ready_try_filter(move |(entry, _)| key.as_ref() != Some(entry))
			.map_ok(at!(1))
			.left_stream(),

		| Route::Legacy(shortstatehash) => self
			.state_full_shortids(*shortstatehash)
			.ready_try_filter(move |(entry, _)| shortstatekey != Some(*entry))
			.map_ok(at!(1))
			.right_stream(),
	})
}

#[implement(StateView)]
#[inline]
fn replaced(&self) -> Option<ShortStateKey> {
	self.cell
		.as_ref()
		.and_then(|cell| cell.shortstatekey)
}

/// Reports whether a base PDU sits under a cell's key.
///
/// The state keys are compared first, so most PDUs skip the type comparison.
fn replaces<E: Event>(key: &TypeStateKey, pdu: &E) -> bool {
	pdu.state_key().is_some_and(|state_key| {
		key.1.as_str() == state_key && key.0.to_cow_str() == pdu.kind().to_cow_str()
	})
}
