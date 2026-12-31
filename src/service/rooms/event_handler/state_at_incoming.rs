use std::sync::atomic::AtomicBool;

use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future::try_join};
use ruma::{EventId, OwnedEventId, RoomId, RoomVersionId};
use tuwunel_core::{
	Error, Result, debug, debug_warn, err, implement,
	itertools::Itertools,
	ref_at, trace,
	utils::stream::{IterStream, TryBroadbandExt, WidebandExt},
};
use tuwunel_matrix::{
	Event, EventTypeExt,
	pdu::check_room_id,
	room::state::resolution::{AuthSet, StateMap},
};

use crate::rooms::{
	manifold::{Derived, Prev},
	short::{ShortEventId, ShortStateHash},
	state::event_row::State as EventState,
};

#[cfg(test)]
mod tests;

type StateIds = StateMap<OwnedEventId>;

/// One prev event as the derivation read it.
///
/// The derivation runs ahead of the room's state lock. What it read is held until
/// the event's state is recorded under that lock, so the event records the state
/// it was checked against even if the prev's row has changed since.
#[derive(Debug)]
pub(super) struct Source {
	/// The state before the prev.
	before: ShortStateHash,

	/// The prev itself, when it is a state event.
	prev: Option<Prev>,
}

enum ForkError {
	State(Error),
	Chain(Error),
	Intern(Error),
}

/// Derives the state before an event from its one prev event's stored state.
///
/// The state is that before the prev with the prev's own cell set, and beside it
/// is what the prev's row named, so the event can be recorded against stored
/// state. `None` when the prev has no readable state.
///
/// # Errors
///
/// A prev event that has a state row and cannot be read, one of another room, or
/// a failure to register the prev's state key.
// TODO: if we know the prev_events of the incoming event we can avoid the
// request and build the state from a known point and resolve if > 1 prev_event
#[implement(super::Service)]
#[tracing::instrument(name = "state1", level = "debug", skip_all)]
pub(super) async fn state_at_incoming_degree_one<Pdu>(
	&self,
	incoming_pdu: &Pdu,
) -> Result<Option<(StateIds, Source)>>
where
	Pdu: Event,
{
	debug_assert!(
		incoming_pdu.prev_events().count() == 1,
		"Incoming PDU must have one prev_event to make this call"
	);

	let prev_event_id = incoming_pdu
		.prev_events()
		.next()
		.expect("at least one prev_event");

	let Ok((prev_shorteventid, row)) = self
		.prev_event_state(prev_event_id)
		.inspect_err(|e| debug_warn!(?prev_event_id, %e, "Missing state at prev_event."))
		.await
	else {
		return Ok(None);
	};

	// Never the row's after-state: the state is built from the one before the prev.
	let prev_event_sstatehash = row.before;

	debug!(?prev_event_id, ?prev_event_sstatehash, "Resolving state at prev_event.");

	let prev_event = self
		.services
		.timeline
		.get_pdu(prev_event_id)
		.map_err(|e| err!(Database("Could not find prev_event, but we know the state: {e:?}")));

	let state = self
		.services
		.state_accessor
		.state_full_keyed_complete(prev_event_sstatehash)
		.map_ok(StateIds::from_iter)
		.map(|state| {
			state
				.inspect_err(|error| {
					debug_warn!(
						%prev_event_id,
						?prev_event_sstatehash,
						%error,
						"Failed to materialize state at prev_event.",
					);
				})
				.ok()
		})
		.map(Ok);

	let (prev_event, state) = try_join(prev_event, state).await?;

	check_room_id(&prev_event, incoming_pdu.room_id())?;

	let Some(state) = state else {
		return Ok(None);
	};

	debug!(
		?prev_event_id,
		?prev_event_sstatehash,
		state_ids = state.len(),
		"Resolved state at prev_event.",
	);

	// Every event holding a `shorteventid_shortstatehash` row passed spec check 5
	// (auth against the state at its own position) as a hard reject; soft failure
	// (spec check 6) still writes the row, so soft-failed events are valid fold
	// inputs while positionally rejected events never gain a row.
	let state = self
		.services
		.state_accessor
		.state_after_event_interned(prev_event_sstatehash, &prev_event)
		.map_ok(|view| view.apply_to_state(state))
		.await?;

	debug_assert!(!state.is_empty(), "should be returning None for empty state");

	let prev = prev_event.state_key().map(|state_key| Prev {
		event: prev_shorteventid,
		cell: prev_event.event_type().with_state_key(state_key),
		base: row.before,
		after: row.after,
	});

	Ok(Some((state, Source { before: row.before, prev })))
}

#[implement(super::Service)]
async fn prev_event_state(&self, prev_event_id: &EventId) -> Result<(ShortEventId, EventState)> {
	let shorteventid = self
		.services
		.short
		.get_shorteventid(prev_event_id)
		.await?;

	self.services
		.state
		.get_event_state(shorteventid)
		.map_ok(|row| (shorteventid, row))
		.await
}

impl Source {
	/// Returns the stored state to record the incoming event's state from.
	///
	/// A state prev is lent whole, since the state after it may need a version of
	/// its own; the state after any other prev is the state before it.
	pub(super) fn derived(&self) -> Derived<'_> {
		self.prev
			.as_ref()
			.map_or(Derived::Handle(self.before), Derived::Prev)
	}
}

#[implement(super::Service)]
#[tracing::instrument(name = "stateN", level = "debug", skip_all)]
pub(super) async fn state_at_incoming_resolved<Pdu>(
	&self,
	incoming_pdu: &Pdu,
	room_id: &RoomId,
	room_version: &RoomVersionId,
) -> Result<Option<StateIds>>
where
	Pdu: Event,
{
	debug_assert!(
		incoming_pdu.prev_events().count() > 1,
		"Incoming PDU should have more than one prev_event for this codepath"
	);

	trace!("Calculating extremity statehashes...");
	let Ok(prevs) = incoming_pdu
		.prev_events()
		.try_stream()
		.broad_and_then(|prev_event_id| {
			let sstatehash = self
				.services
				.state
				.pdu_shortstatehash(prev_event_id);

			let prev_event = self.services.timeline.get_pdu(prev_event_id);

			try_join(sstatehash, prev_event).inspect_err(move |e| {
				debug_warn!(?prev_event_id, %e, "Missing state at prev_event.");
			})
		})
		.try_collect::<Vec<_>>()
		.await
	else {
		return Ok(None);
	};

	trace!("Calculating fork states...");
	prevs
		.iter()
		.try_for_each(|(_, pdu)| check_room_id(pdu, room_id))?;

	let forks = prevs
		.into_iter()
		.sorted_unstable_by(|a, b| fork_identity(a).cmp(&fork_identity(b)))
		.dedup_by(|a, b| fork_identity(a) == fork_identity(b))
		.stream()
		.wide_then(|(sstatehash, prev_event)| {
			self.state_at_incoming_fork(room_id, room_version, sstatehash, prev_event)
		})
		.map(|fork| match fork {
			| Ok(fork) => Ok(Ok(fork)),
			| Err(ForkError::State(error)) => Ok(Err(error)),
			| Err(ForkError::Chain(error) | ForkError::Intern(error)) => Err(error),
		})
		.try_collect::<Vec<_>>()
		.await?;

	let Ok((fork_states, auth_chain_sets)): Result<(Vec<_>, Vec<_>)> = forks
		.into_iter()
		.process_results(|complete| complete.unzip())
		.inspect_err(|error| debug_warn!(%error, "Failed to materialize sibling fork state."))
	else {
		return Ok(None);
	};

	let fork_states = fork_states.into_iter().stream();
	let auth_chain_sets = auth_chain_sets.into_iter().stream();

	trace!("Resolving state");
	let new_state = self
		.state_resolution(room_id, room_version, fork_states, auth_chain_sets, None)
		.inspect_ok(|_| trace!("State resolution done."))
		.map(Result::ok)
		.await;

	Ok(new_state)
}

/// The fork a prev event contributes to resolution.
///
/// A prev's snapshot is the state before it, so a state prev also carries its
/// own event; siblings sharing a snapshot share a fork only when neither sets
/// state.
fn fork_identity<Pdu>(
	(sstatehash, prev_event): &(ShortStateHash, Pdu),
) -> (ShortStateHash, Option<&EventId>)
where
	Pdu: Event,
{
	let leaf = prev_event
		.state_key()
		.map(|_| prev_event.event_id());

	(*sstatehash, leaf)
}

#[implement(super::Service)]
#[tracing::instrument(
	name = "fork",
	level = "debug",
	skip_all,
	fields(
		?sstatehash,
		prev_event = ?prev_event.event_id(),
	)
)]
async fn state_at_incoming_fork<Pdu>(
	&self,
	room_id: &RoomId,
	room_version: &RoomVersionId,
	sstatehash: ShortStateHash,
	prev_event: Pdu,
) -> Result<(StateIds, AuthSet<OwnedEventId>), ForkError>
where
	Pdu: Event,
{
	// Every event holding a `shorteventid_shortstatehash` row passed spec check 5
	// (auth against the state at its own position) as a hard reject; soft failure
	// (spec check 6) still writes the row, so soft-failed events are valid fold
	// inputs while positionally rejected events never gain a row.
	let snapshot = self
		.services
		.state_accessor
		.state_full_keyed_complete(sstatehash)
		.map_err(ForkError::State)
		.await?;

	// The prev goes last, so it replaces the snapshot's entry in the map while
	// `fork_chain` still starts from the entry it replaces.
	let leaf = self
		.services
		.state_accessor
		.state_after_event_interned(sstatehash, &prev_event)
		.map_ok(|view| view.apply_to_state(snapshot))
		.map_err(ForkError::Intern)
		.await?;

	trace!(
		prev_event = ?prev_event.event_id(),
		?sstatehash,
		leaf_states = leaf.len(),
		"leaf state after event"
	);

	let starting_events = leaf.iter().map(ref_at!(1)).map(AsRef::as_ref);

	let chain = self
		.fork_chain(room_id, room_version, starting_events)
		.map_err(ForkError::Chain)
		.await?;

	// Which of two equal keys a collected map keeps is unspecified.
	let state = leaf
		.into_iter()
		.fold(StateIds::new(), |mut state, (key, event_id)| {
			state.insert(key, event_id);
			state
		});

	Ok((state, chain))
}

/// Collects the full auth chain for one fork branch.
///
/// The chain walk dedups short ids, so the ids are distinct unless a damaged
/// short-id mapping repeats one, which the auth difference counts once.
/// Iteration order is arbitrary.
#[implement(super::Service)]
pub(super) async fn fork_chain<'a, Events>(
	&'a self,
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	starting_events: Events,
) -> Result<AuthSet<OwnedEventId>>
where
	Events: Iterator<Item = &'a EventId> + Clone + ExactSizeIterator + Send + 'a,
{
	self.services
		.auth_chain
		.event_ids_iter(room_id, room_version, starting_events)
		.try_collect()
		.map_ok(AuthSet::from_distinct)
		.await
}

/// Collects the strict full auth chain for one fork branch.
///
/// The shared completeness flag is cleared when a polled chain source cannot
/// be loaded.
#[implement(super::Service)]
pub(super) async fn fork_chain_strict<'a, Events>(
	&'a self,
	room_id: &'a RoomId,
	room_version: &'a RoomVersionId,
	starting_events: Events,
	complete: &'a AtomicBool,
) -> Result<AuthSet<OwnedEventId>>
where
	Events: Iterator<Item = &'a EventId> + Clone + ExactSizeIterator + Send + 'a,
{
	self.services
		.auth_chain
		.event_ids_iter_strict(room_id, room_version, starting_events, complete)
		.try_collect()
		.map_ok(AuthSet::from_distinct)
		.await
}

/// Applies an event to the state before it.
///
/// A state event takes the cell under its own type and state key; any other
/// event leaves the state as it was.
pub(super) fn apply_event<Pdu>(mut state: StateIds, pdu: &Pdu) -> StateIds
where
	Pdu: Event,
{
	state.extend(pdu.state_key().map(|state_key| {
		let key = pdu.event_type().with_state_key(state_key);

		(key, pdu.event_id().to_owned())
	}));

	state
}
