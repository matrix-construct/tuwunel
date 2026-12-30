//! Preparing an incoming event's state for its write.
//!
//! The snapshot before the event and the room's next snapshot are saved ahead,
//! being addressed by their digest. The event's association with the former,
//! and an accepted event's membership replay of the latter, are prepared for
//! the event's own write.

use std::collections::HashMap;

use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt, future::ready};
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{
	Result, boxed, debug, implement, trace,
	utils::{
		BoolExt, IterStream, OptionExt, ReadyExt,
		future::{ExtExt, TryExtExt},
		result::NotFound,
	},
};
use tuwunel_matrix::{Event, PduEvent, room::state::resolution::StateMap};

use super::Accepted;
use crate::rooms::{
	short::{ShortEventId, ShortStateHash},
	state::{Events, RoomMutexGuard},
	state_compressor::{CompressedState, HashSetCompressStateEvent},
	timeline::IncomingState,
};

/// The room's next snapshot, saved before the accepted event's write, and the
/// membership events it adds.
///
/// The snapshot is already stored, being addressed by its digest; the
/// membership changes it adds await the replay the event's write stages.
pub(super) struct StateAfter {
	shortstatehash: ShortStateHash,
	added_members: Events,
}

/// An event's short ID and the snapshot before it.
///
/// Both are stored ahead; the event's write stages their association, whether
/// it accepts or soft-fails the event.
pub(super) type EventStateBefore = (ShortEventId, ShortStateHash);

/// Records the state before an event ahead of its write: memoized when it is
/// reusable, and saved as the event's snapshot.
///
/// The event's preceding snapshot is distinct from resolved current state. Its
/// association with the event is returned with the event's short ID, for the
/// event's write to stage under either verdict. A failed read of the
/// snapshot's identity refuses the event before its write; the memo is best
/// effort.
#[implement(super::super::Service)]
pub(super) async fn record_state_before(
	&self,
	&Accepted { room_id, pdu, compressed, .. }: &Accepted<'_>,
	reusable: bool,
) -> Result<EventStateBefore> {
	let event_id = pdu.event_id();

	if reusable {
		self.cache_resolved_state(room_id, event_id, compressed.clone())
			.await;
	}

	self.services
		.state
		.prepare_event_state(event_id, room_id, compressed)
		.await
}

/// Prepares the room's next current state when an accepted event moves it.
///
/// Only an accepted event reaches it; a soft-failed one never moves the room's
/// state. A state event always moves it. So does an event naming a soft-failed
/// prev, whose branch state may hold the soft-failed event and now meets
/// current state at a forward extremity; resolution decides whether that event
/// stays.
///
/// # Errors
///
/// A failed read of a prev's soft-fail marker or timeline row, or a failed
/// preparation of the next state.
#[implement(super::super::Service)]
pub(super) async fn prepare_accepted_state_after(
	&self,
	accepted: Accepted<'_>,
	state_lock: &RoomMutexGuard,
) -> Result<Option<StateAfter>> {
	let moves_state =
		accepted.pdu.state_key().is_some() || self.adopts_soft_failed(accepted.pdu).await?;

	moves_state
		.then_async(|| {
			self.resolve_and_prepare_state_after(accepted, state_lock)
				.boxed() // cold arm: state event or adopted branch
		})
		.map(Option::transpose)
		.await
}

/// Reports whether `pdu` names a previous event withheld as soft-failed.
///
/// The prevs are read in order, so an error is the first unreadable prev's.
///
/// # Errors
///
/// A failed marker or mapping read of a prev.
#[implement(super::super::Service)]
pub(super) async fn adopts_soft_failed(&self, pdu: &PduEvent) -> Result<bool> {
	pdu.prev_events()
		.try_stream()
		.and_then(|prev| self.withheld_prev(prev))
		.try_any(ready)
		.await
}

/// Reports whether `prev` is withheld as soft-failed.
///
/// A withheld prev carries a marker and has no timeline row. A marker beside a
/// timeline row, left by a write that once cleared it apart from the
/// promotion, does not count.
///
/// # Errors
///
/// A failed marker or mapping read.
#[implement(super::super::Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%prev,
	),
)]
async fn withheld_prev(&self, prev: &EventId) -> Result<bool> {
	let marked = self
		.services
		.pdu_metadata
		.is_event_soft_failed(prev)
		.await;

	#[cfg(test)]
	let marked = self.prev_marker.read(marked);

	if !marked? {
		return Ok(false);
	}

	self.services
		.timeline
		.get_pdu_id(prev)
		.map(NotFound::present)
		.map_ok(|placed| placed.is_none())
		.await
}

/// Prepares the state after an accepted event as the room's current state.
///
/// A state event that extends the room's state as its sole forward extremity
/// meets no other branch, so its state after is installed as it is: resolving
/// it against the state it extends can hand its cell back to the event it
/// replaced. The state after any other event is resolved against the room's.
/// The snapshot is saved, and the member events among the cells it adds to the
/// room's state are read for the event's write to replay.
///
/// # Errors
///
/// Returns a failed resolution or snapshot write, or a failed read of an added
/// cell's event that may be a member's.
#[implement(super::super::Service)]
async fn resolve_and_prepare_state_after(
	&self,
	Accepted {
		room_id,
		room_version,
		pdu,
		state_before,
		compressed,
		sole_extremity,
		..
	}: Accepted<'_>,
	_state_lock: &RoomMutexGuard,
) -> Result<StateAfter> {
	let extends_room_state = sole_extremity
		&& pdu.state_key().is_some()
		&& self.is_room_state(room_id, compressed).await;

	let new_room_state = if extends_room_state {
		trace!("Extending room state.");
		self.services
			.state
			.compressed_state_after(pdu, compressed)
			.await?
	} else {
		let incoming_state = self.incoming_state(pdu, state_before).await?;

		let incoming_state = self.keyed_incoming(incoming_state).await;

		trace!("Resolving new room state.");
		let resolved = self
			.resolve_state(room_id, room_version, incoming_state)
			.debug_boxed() // size firewall
			.await?;

		self.services
			.state_compressor
			.compress_state_map(&resolved)
			.await?
	};

	trace!("Saving new room state.");
	let HashSetCompressStateEvent { shortstatehash, added, removed } = self
		.services
		.state_compressor
		.save_state(room_id, new_room_state)
		.await?;

	debug!(
		?shortstatehash,
		added = added.len(),
		removed = removed.len(),
		"Preparing new room state."
	);

	let added_members = self.services.state.replay_events(&added).await?;

	Ok(StateAfter { shortstatehash, added_members })
}

/// Checks whether a compressed state is the room's current state.
///
/// The caller holds the room's state lock, so the answer holds until it
/// installs the next state. A failed read answers no, so the caller falls back
/// to state resolution.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn is_room_state(&self, room_id: &RoomId, state: &CompressedState) -> bool {
	let Ok(shortstatehash) = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
	else {
		return false;
	};

	self.services
		.state_accessor
		.state_equals(shortstatehash, state)
		.unwrap_or_default()
		.await
}

/// Returns the state after an event, the incoming fork its resolution takes.
///
/// A state event takes the cell under its state key; any other event leaves
/// the state as it was.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn incoming_state(
	&self,
	incoming_pdu: &PduEvent,
	state_before: HashMap<u64, OwnedEventId>,
) -> Result<HashMap<u64, OwnedEventId>> {
	let entry = incoming_pdu
		.state_key()
		.map_async(async |state_key| {
			let event_type: StateEventType = incoming_pdu.event_type().to_cow_str().into();

			self.services
				.short
				.get_or_create_shortstatekey(&event_type, state_key)
				.map_ok(|shortstatekey| (shortstatekey, incoming_pdu.event_id().to_owned()))
				.await
		})
		.await
		.transpose()?;

	debug!(
		event_id = ?incoming_pdu.event_id(),
		shortstatekey = ?entry.as_ref().map(|(shortstatekey, _)| shortstatekey),
		state_before = state_before.len(),
		"Adding event to state."
	);

	Ok(with_entry(state_before, entry))
}

fn with_entry(
	mut state: HashMap<u64, OwnedEventId>,
	entry: Option<(u64, OwnedEventId)>,
) -> HashMap<u64, OwnedEventId> {
	state.extend(entry);
	state
}

/// Keys an incoming state by type and state key, leaving out a key that does
/// not resolve.
#[implement(super::super::Service)]
async fn keyed_incoming(&self, state: HashMap<u64, OwnedEventId>) -> StateMap<OwnedEventId> {
	let shortstatekeys = state.keys().copied().stream();
	let event_ids = state.values().cloned().stream();

	self.services
		.short
		.multi_get_statekey_from_short(shortstatekeys)
		.zip(event_ids)
		.ready_filter_map(|(key, event_id)| Some((key.ok()?, event_id)))
		.collect()
		.await
}

/// Prepares an accepted event's state for its write.
///
/// That is its association with the snapshot before it, and the membership
/// replay of the room's next state.
///
/// The append applies the transition of the member a member event names at the
/// event's count, so the replay leaves that member out. Push includes that
/// member's change from its skipped cell and takes the other changes from their
/// prepared transitions.
///
/// # Errors
///
/// Errors reading a replayed transition's inputs propagate. If a member's
/// joined read fails, push uses that member's indexed membership.
#[implement(super::super::Service)]
// size firewall
#[boxed(debug)]
#[tracing::instrument(name = "prepare_incoming", level = "debug", skip_all)]
pub(super) async fn prepare_incoming_state<'a>(
	&'a self,
	pdu: &'a PduEvent,
	(shorteventid, before): EventStateBefore,
	after: Option<&'a StateAfter>,
	promoted: bool,
) -> Result<IncomingState<'a>> {
	let room_id = pdu.room_id();
	let state = &self.services.state;
	let member = pdu.member_target();

	let replay = after
		.map_async(|after| state.prepare_replay(room_id, &after.added_members, member))
		.map(Option::transpose)
		.await?;

	let joins = after
		.zip(replay.as_ref())
		.map_async(|(after, replay)| state.replay_joins(replay, &after.added_members, member))
		.map(Option::unwrap_or_default)
		.await;

	Ok(IncomingState {
		shorteventid,
		before,
		after: after.map(|after| after.shortstatehash),
		replay,
		joins,
		promoted,
	})
}
