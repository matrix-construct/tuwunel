//! Preparing an incoming event's state for its write.
//!
//! The state before the event and the room's next state are prepared against the
//! states already stored, and staged in the event's own write with the event's
//! association with them and the membership replay of the latter. Only a state
//! kept for a retry of the event is written ahead, with the memo naming it.

use futures::{FutureExt, TryFutureExt, TryStreamExt, future::ready};
use ruma::{EventId, OwnedEventId, events::StateEventType};
use tuwunel_core::{
	Result, boxed, debug, implement, trace,
	utils::{
		BoolExt, IterStream, OptionExt,
		future::{ExtExt, TryExtExt},
		result::NotFound,
	},
};
use tuwunel_matrix::{Event, PduEvent, room::state::resolution::StateMap};

use super::{
	super::state_at_incoming::{Source, apply_event},
	Accepted, ResolvedVia,
};
use crate::rooms::{
	manifold::{Before, Derived},
	short::{ShortEventId, ShortStateHash},
	state::{Events, RoomMutexGuard, added_cells},
	timeline::{IncomingState, StateAfter},
};

/// An event's short ID and the state before it.
///
/// The event's write stages their association, and the state when it is a new
/// version, whether it accepts or soft-fails the event.
pub(super) type EventStateBefore = (ShortEventId, Before);

/// How a state event's next room state follows from the state before it.
///
/// An event whose base holds the room's own state sets its cell over that state.
/// Beside a surviving branch, or on a base that differs, the state after it is
/// resolved with the room's.
#[derive(Clone, Copy, Debug)]
enum Extends {
	/// Other forward extremities survive the event.
	Survivors,

	/// The state before the event is the room's own version.
	Handle,

	/// Another version holds the same state as the room's.
	Content,

	/// The states differ, or the room's could not be read.
	Differs,
}

/// Settles the state before an event ahead of its write.
///
/// That state, distinct from resolved current state, is the one the prev
/// event's row or the memo names when the resolution read either. A state
/// derived otherwise is compared with the room's and is a new version when it
/// differs. The event's write stages a new version with the event's association,
/// under either verdict. With `memo`, the version is written here instead, with
/// the memo naming it for a retry of the event, and that write stages the
/// association alone.
///
/// # Errors
///
/// A failed read of the prev event's row, of the room's state or of an event's
/// short ID refuses the event before its write.
#[implement(super::super::Service)]
pub(super) async fn record_state_before(
	&self,
	Accepted { room_id, pdu, state_before, .. }: &Accepted<'_>,
	(via, source): (ResolvedVia, Option<&Source>),
	memo: Option<&EventId>,
	state_lock: &RoomMutexGuard,
) -> Result<EventStateBefore> {
	let short = &self.services.short;
	let shorteventid = short
		.get_or_create_shorteventid(pdu.event_id())
		.await?;

	let short_state: StateMap<ShortEventId>;
	let derived = match (via, source) {
		| (_, Some(source)) => source.derived(),
		| (ResolvedVia::Memo(handle), None) => Derived::Handle(handle),
		| (_, None) => {
			short_state = short
				.get_or_create_short_state(state_before)
				.await?
				.map(|(cell, shorteventid)| (cell.clone(), shorteventid))
				.collect();

			Derived::State(&short_state)
		},
	};

	let cell = pdu
		.state_key()
		.map(|state_key| (StateEventType::from(pdu.kind().to_cow_str()), state_key));

	let cell = cell
		.as_ref()
		.map(|(kind, state_key)| (kind, *state_key));

	let before = self
		.services
		.manifold
		.before_state(room_id, &derived, cell, memo, state_lock)
		.await?;

	Ok((shorteventid, before))
}

/// Prepares the room's next current state when an accepted event moves it.
///
/// Only an accepted event reaches it; a soft-failed one never moves the room's
/// state. A state event always moves it. So does an event naming a soft-failed
/// prev, whose branch state may hold the soft-failed event and now meets
/// current state at a forward extremity; resolution decides whether that event
/// stays.
///
/// Beside the next state are the member events it adds to the room's state, for
/// the event's write to replay. The caller holds the room's state lock.
///
/// # Errors
///
/// A failed read of a prev's soft-fail marker or timeline row, or a failed
/// preparation of the next state.
#[implement(super::super::Service)]
pub(super) async fn prepare_accepted_state_after(
	&self,
	accepted: Accepted<'_>,
	before: &EventStateBefore,
	state_lock: &RoomMutexGuard,
) -> Result<Option<(StateAfter, Events)>> {
	let moves_state =
		accepted.pdu.state_key().is_some() || self.adopts_soft_failed(accepted.pdu).await?;

	moves_state
		.then_async(|| {
			self.resolve_and_prepare_state_after(accepted, before, state_lock)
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
///
/// # Errors
///
/// Returns a failed resolution, a failed read of the room's state, or a failed
/// read of a member event among the cells the next state adds.
#[implement(super::super::Service)]
async fn resolve_and_prepare_state_after(
	&self,
	accepted: Accepted<'_>,
	(shorteventid, before): &EventStateBefore,
	_state_lock: &RoomMutexGuard,
) -> Result<(StateAfter, Events)> {
	let (room_id, pdu) = (accepted.room_id, accepted.pdu);
	let state_key = pdu.state_key();
	let extends = state_key
		.map_async(|_| {
			self.extends_room_state(&accepted, before.handle())
				.inspect(|outcome| debug!(?outcome, "Compared a state event's base."))
		})
		.await;

	let extended =
		state_key.filter(|_| matches!(extends, Some(Extends::Handle | Extends::Content)));

	let after = match extended {
		| None => self.resolve_state_after(accepted).await?,
		| Some(state_key) => {
			trace!("Extending room state.");
			let kind: StateEventType = pdu.kind().to_cow_str().into();
			let state = self
				.services
				.manifold
				.prepare_cell(room_id, &kind, state_key, *shorteventid)
				.await?;

			StateAfter { state, recorded: true }
		},
	};

	let changes = after.state.changes();

	debug!(changed = changes.len(), "Preparing new room state.");

	let added_members = self
		.services
		.state
		.replay_events(added_cells(changes))
		.await?;

	Ok((after, added_members))
}

/// Finds whether a state event extends the room's current state.
///
/// As the sole forward extremity it does when the state before it is the room's.
/// That is so at once when `before`, the handle of the event's base, is the
/// room's own; any other base is compared with the room's state entry by entry.
/// The caller holds the room's state lock, so the answer holds until it installs
/// the next state. A failed read answers that the two differ, so the caller falls
/// back to state resolution.
#[implement(super::super::Service)]
async fn extends_room_state(
	&self,
	Accepted {
		room_id, state_before, sole_extremity, ..
	}: &Accepted<'_>,
	before: Option<ShortStateHash>,
) -> Extends {
	if !sole_extremity {
		return Extends::Survivors;
	}

	let Ok(tail) = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await
	else {
		return Extends::Differs;
	};

	if before == Some(tail) {
		return Extends::Handle;
	}

	self.services
		.state_accessor
		.state_equals(tail, state_before)
		.unwrap_or_default()
		.await
		.map_or(Extends::Differs, || Extends::Content)
}

/// Resolves the state after an event with the room's current state.
///
/// The result is also the state after a state event when the resolution changes
/// nothing of it. The state before a non-state event is also the one after it, so
/// only the former is recorded.
#[implement(super::super::Service)]
async fn resolve_state_after(
	&self,
	Accepted {
		room_id, room_version, pdu, state_before, ..
	}: Accepted<'_>,
) -> Result<StateAfter> {
	trace!("Resolving new room state.");
	let incoming = incoming_state(pdu, state_before);
	let own = pdu.state_key().map(|_| incoming.clone());
	let resolved = self
		.resolve_state(room_id, room_version, incoming)
		.debug_boxed() // size firewall
		.await?;

	let recorded = own.is_some_and(|own| own == resolved);
	let cells = self
		.services
		.short
		.get_or_create_short_state(&resolved)
		.await?;

	let state = self
		.services
		.manifold
		.prepare_full(room_id, cells)
		.await?;

	Ok(StateAfter { state, recorded })
}

/// Returns the state after an event, the incoming fork its resolution takes.
///
/// A state event takes the cell under its state key; any other event leaves
/// the state as it was.
fn incoming_state(
	incoming_pdu: &PduEvent,
	state_before: StateMap<OwnedEventId>,
) -> StateMap<OwnedEventId> {
	debug!(
		event_id = ?incoming_pdu.event_id(),
		event_type = ?incoming_pdu.event_type(),
		state_key = ?incoming_pdu.state_key(),
		state_before = state_before.len(),
		"Adding event to state."
	);

	apply_event(state_before, incoming_pdu)
}

/// Prepares an accepted event's state for its write.
///
/// That is its association with the state before it, the room's next state and
/// the membership replay of what that state adds.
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
	(after, added_members): (Option<StateAfter>, Option<&'a Events>),
	promoted: bool,
) -> Result<IncomingState<'a>> {
	let room_id = pdu.room_id();
	let state = &self.services.state;
	let member = pdu.member_target();

	let replay = added_members
		.map_async(|added| state.prepare_replay(room_id, added, member))
		.map(Option::transpose)
		.await?;

	let joins = added_members
		.zip(replay.as_ref())
		.map_async(|(added, replay)| state.replay_joins(replay, added, member))
		.map(Option::unwrap_or_default)
		.await;

	Ok(IncomingState {
		shorteventid,
		before,
		after,
		replay,
		joins,
		promoted,
	})
}
