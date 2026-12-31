//! A remote join's own state, prepared from the state its response names.
//!
//! The response's state is saved ahead as the snapshot before the join. The
//! join's association with that snapshot, and the join's own snapshot, commit
//! with the join.

use futures::FutureExt;
use ruma::OwnedEventId;
use tuwunel_core::{Result, implement, result::NotFound};
use tuwunel_database::Txn;
use tuwunel_matrix::{PduEvent, room::state::resolution::StateMap};

use super::{Events, LocalState, RoomMutexGuard, Service, StagedState};
use crate::rooms::{short::ShortStateHash, state_compressor::HashSetCompressStateEvent};

/// A remote join's own state, prepared from the room state its response names.
///
/// [`Service::stage_joined_state`] stages it in the join's write.
pub(crate) struct JoinedState {
	/// The snapshot the room's pointer names under the lock; none for a first
	/// join.
	committed: Option<ShortStateHash>,

	/// The join's change to the response's state, the state before the join.
	local: LocalState,
}

impl JoinedState {
	/// Whether the join replaces the room's current state.
	///
	/// False only for a join that keeps the state before it, when that state is
	/// already the room's.
	#[inline]
	#[must_use]
	pub(crate) fn replaces(&self) -> bool {
		self.local.changes_state() || self.committed != self.local.before()
	}
}

/// Prepares a remote join's state from the room state its response names.
///
/// The response's state is saved ahead, being addressed by its digest, its delta
/// laid out on the room's snapshot. Returned beside the join's state are the
/// member events the response's state adds to the room's state, for the join's
/// write to replay. The caller holds the room's state lock.
///
/// # Errors
///
/// A failed read of the room's state pointer, or of an event or a state key of
/// the response's state, a failed save of that state, or a failure to lay out
/// the join's change. The saved state may remain.
#[implement(Service)]
pub(crate) async fn prepare_joined_state(
	&self,
	pdu: &PduEvent,
	state: &StateMap<OwnedEventId>,
) -> Result<(JoinedState, Events)> {
	let state_compressor = &self.services.state_compressor;
	let compressed = state_compressor.compress_state_map(state).await?;
	let committed = self
		.get_room_shortstatehash(&pdu.room_id)
		.map(NotFound::present)
		.await?;

	let HashSetCompressStateEvent { shortstatehash: before, added, .. } = state_compressor
		.save_state_on(compressed, committed)
		.await?;

	let events = self.replay_added(&added).await?;

	// On a first join the whole response's state, released before the write.
	drop(added);

	let local = self.prepare_local_state_on(pdu, before).await?;

	Ok((JoinedState { committed, local }, events))
}

/// Stages a remote join's prepared state in the join's write.
///
/// As [`Service::stage_local_state`], with the response's state as the state
/// before the join.
///
/// # Errors
///
/// State the room refuses; the caller drops the write.
#[implement(Service)]
pub(crate) fn stage_joined_state(
	&self,
	txn: Txn,
	JoinedState { local, .. }: JoinedState,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, StagedState)> {
	self.stage_local_state(txn, local, state_lock)
}
