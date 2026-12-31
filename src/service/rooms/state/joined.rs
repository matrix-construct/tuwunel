//! A remote join's own state, prepared from the state its response names.
//!
//! The response's state is the state before the join, and the join's change
//! follows it. Both versions, and the join's association with them, commit with
//! the join.

use ruma::{OwnedEventId, events::StateEventType};
use tuwunel_core::{Result, implement, utils::IterStream};
use tuwunel_database::Txn;
use tuwunel_matrix::{Event, PduEvent, room::state::resolution::StateMap};

use super::{Events, RoomMutexGuard, Service, StagedState};
use crate::rooms::{
	manifold::{Chained, Handles, Prepared, Staged},
	short::ShortEventId,
};

/// A remote join's own state, prepared from the room state its response names.
///
/// [`Service::stage_joined_state`] stages it in the join's write.
pub(crate) struct JoinedState {
	shorteventid: ShortEventId,

	/// The response's state against the room's, the state before the join.
	first: Prepared,

	/// The join's change to the response's state; none when that state holds the
	/// join.
	second: Option<Chained>,
}

/// Prepares a remote join's state from the room state its response names.
///
/// Only short event IDs are written here. Returned beside the join's state are
/// the member events the response's state adds to the room's state, for the
/// join's write to replay. The caller holds the room's state lock until that
/// write commits.
///
/// # Errors
///
/// A failed read of the room's state, of a member event the response's state adds
/// to it, or of the short ID of the join or of an event of that state.
#[implement(Service)]
pub(crate) async fn prepare_joined_state(
	&self,
	pdu: &PduEvent,
	state: &StateMap<OwnedEventId>,
) -> Result<(JoinedState, Events)> {
	let (short, manifold) = (&self.services.short, &self.services.manifold);
	let room_id = pdu.room_id();
	let cells = short.get_or_create_short_state(state).await?;
	let first = manifold.prepare_full(room_id, cells).await?;
	let added = first.changes().iter().try_stream();
	let events = self.replay_events(added).await?;
	let shorteventid = short
		.get_or_create_shorteventid(pdu.event_id())
		.await?;

	// A join's state key is its sender.
	let (kind, joiner) = (StateEventType::RoomMember, pdu.sender().as_str());
	let second = manifold
		.prepare_next(room_id, &first, &kind, joiner, shorteventid)
		.await?;

	Ok((JoinedState { shorteventid, first, second }, events))
}

/// Stages a remote join's prepared state in the join's write.
///
/// The response's state and the join's change to it are one version each, the
/// join's the newer; either is left out when it changes nothing. The join's
/// association records the state before it and the state after it.
///
/// # Errors
///
/// A room whose state moved since the join's was prepared, or a failed read of
/// what the versions are staged over; the caller drops the write.
///
/// # Panics
///
/// The response's state was prepared with neither a version nor a tail.
#[implement(Service)]
pub(crate) async fn stage_joined_state(
	&self,
	txn: Txn,
	pdu: &PduEvent,
	joined: JoinedState,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, StagedState)> {
	let replaces = joined.replaces();
	let JoinedState { shorteventid, first, second } = joined;
	let kept = first.tail.filter(|_| first.version.is_none());
	let versions = first.version.into_iter().chain(second);
	let (txn, handles, count) = match replaces {
		| false => (txn, Handles::new(), None),
		| true => {
			let (txn, Staged { handles, count }) = self
				.services
				.manifold
				.stage_chain(txn, pdu.room_id(), versions, state_lock)
				.await?;

			(txn, handles, Some(count))
		},
	};

	let before = kept
		.or_else(|| handles.first().copied())
		.expect("a join's state follows the response's");

	let after = handles.last().copied().unwrap_or(before);
	let txn = self.stage_event_state(txn, shorteventid, before, Some(after));

	Ok((txn, StagedState { shortstatehash: after, count }))
}

impl JoinedState {
	/// Whether the join replaces the room's current state.
	///
	/// False only for a join that keeps the state before it, when that state is
	/// already the room's.
	#[inline]
	#[must_use]
	pub(crate) fn replaces(&self) -> bool {
		self.first.version.is_some() || self.second.is_some()
	}
}
