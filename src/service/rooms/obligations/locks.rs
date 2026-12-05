//! The locks a record's run holds from its record's re-read through its commit.
//!
//! Every run holds its event's evaluation lock. An adoption also holds the
//! room's state lock, which every writer of a thread's summary holds, taken
//! first, so no evaluation lock is held while state is awaited.

use tuwunel_core::implement;
use tuwunel_matrix::{Event, pdu::PduEvent};

use super::{Effect, Service};
use crate::rooms::{state::RoomMutexGuard, timeline::EventMutexGuard};

/// Each run holds its event's evaluation lock, and an adoption the room's
/// state lock as well.
///
/// The event guard is released before the state guard, the reverse of the
/// order they are taken in.
pub(super) struct Locks {
	_event: EventMutexGuard,
	_state: Option<RoomMutexGuard>,
}

#[implement(Service)]
pub(super) async fn lock(&self, effect: Effect, pdu: &PduEvent) -> Locks {
	let state = match effect {
		| Effect::AdoptReplies => self
			.services
			.state
			.mutex
			.lock(pdu.room_id())
			.await
			.into(),
		| Effect::Search | Effect::Federation | Effect::Appservice | Effect::Probe => None,
	};

	let event = self
		.services
		.timeline
		.mutex_event
		.lock(pdu.event_id())
		.await;

	Locks { _event: event, _state: state }
}
