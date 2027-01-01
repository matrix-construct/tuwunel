#[cfg(test)]
mod tests;

use futures::TryFutureExt;
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{Result, debug_warn, implement, result::NotFound, warn};
use tuwunel_database::{Deserialized, Txn};
use tuwunel_matrix::{EventTypeExt, room::state::resolution::StateMap};

use crate::rooms::short::ShortStateHash;

type StateIds = StateMap<OwnedEventId>;

/// Loads state resolved for an event outside the timeline by event id.
///
/// The value is a non-authoritative state handle that avoids a repeat
/// `/state_ids` fetch. A successful positional check can later promote the
/// materialized state into the event's authoritative state row.
///
/// A hit requires strict state materialization and a live create-event canary,
/// and returns the handle the memo names with the state it holds. Missing cache
/// data remains a miss. So is a handle without a version, which the memo of a
/// purged room can name. Materialization failures remain errors.
#[implement(super::Service)]
pub(super) async fn cached_resolved_state(
	&self,
	event_id: &EventId,
) -> Result<Option<(ShortStateHash, StateIds)>> {
	let Some(shortstatehash): Option<ShortStateHash> = self
		.db
		.eventid_resolvedstate
		.get(event_id)
		.await
		.deserialized()
		.optional()?
	else {
		return Ok(None);
	};

	let Some(version) = self
		.services
		.manifold
		.resolve(shortstatehash)
		.await?
	else {
		return Ok(None);
	};

	let state = self
		.services
		.state_accessor
		.state_full_keyed_complete(&version)
		.map_ok(StateIds::from_iter)
		.await?;

	// A room purge drops the events this map names; the create event goes only in
	// a full purge, so reject the hit when it is gone and let the caller refetch.
	let create_key = StateEventType::RoomCreate.with_state_key("");
	let Some(create_event_id) = state.get(&create_key) else {
		return Ok(None);
	};

	let create_present = self
		.services
		.timeline
		.pdu_exists(create_event_id)
		.await;

	let hit = create_present.then_some((shortstatehash, state));

	Ok(hit)
}

/// Memoizes the state a local walk resolved for an event, without the room's
/// state lock.
///
/// The state is stored as a version beside the room's current one, in one write
/// with the memo naming it; a state equal to the room's is the room's own
/// version. Best effort: a failure is logged and leaves the next walk to resolve
/// again.
#[implement(super::Service)]
pub(super) async fn memoize_resolved_state(
	&self,
	room_id: &RoomId,
	event_id: &EventId,
	state: &StateIds,
) {
	let manifold = &self.services.manifold;
	let Ok(tail) = self
		.services
		.state
		.get_room_shortstatehash(room_id)
		.inspect_err(|error| debug_warn!(%event_id, %error, "No room state to memoize over."))
		.await
	else {
		return;
	};

	let Ok(cells) = self
		.services
		.short
		.get_or_create_short_state(state)
		.inspect_err(|error| warn!(%event_id, %error, "Resolved fork state not memoized."))
		.await
	else {
		return;
	};

	let Ok(grouped) = manifold
		.prepare_group(room_id, tail, cells)
		.inspect_err(|error| debug_warn!(%event_id, %error, "Failed to cache resolved state."))
		.await
	else {
		return;
	};

	let _handle = manifold.write_memo(grouped, tail, event_id);
}

/// Stages the memo of the state resolved for an event outside the timeline.
///
/// The memo names the state's handle, so the caller commits it together with the
/// state it names.
#[implement(super::Service)]
pub(crate) fn stage_resolved_state(
	&self,
	mut txn: Txn,
	event_id: &EventId,
	shortstatehash: ShortStateHash,
) -> Txn {
	txn.insert_raw(&self.db.eventid_resolvedstate, event_id, shortstatehash.to_be_bytes());
	txn
}
