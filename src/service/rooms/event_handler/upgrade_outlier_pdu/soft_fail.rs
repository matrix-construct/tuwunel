//! A soft-failed event's verdict, committed in one write.
//!
//! A soft-failed event never enters the timeline, but its association with the
//! state before it, that state when new, the references to its prev events, the room's remaining
//! forward extremities, its soft-fail marker, a withheld sticky event's
//! candidate and a waiting redaction's pending row commit together, so a crash
//! leaves all of them or none.

use std::borrow::Borrow;

use ruma::{EventId, OwnedEventId};
use tuwunel_core::{Result, implement, utils::BoolExt};
use tuwunel_matrix::{Event, PduEvent};

use super::state::EventStateBefore;
use crate::rooms::state::RoomMutexGuard;

/// A soft-failed event's verdict, read ahead of its write.
pub(super) struct Verdict<'a> {
	/// The event, which stays an outlier.
	pub(super) pdu: &'a PduEvent,

	/// Its short ID, stored ahead, and the state before it, stored here when new.
	pub(super) before: EventStateBefore,

	/// The room's remaining forward extremities; an empty slice keeps the
	/// stored ones.
	pub(super) leafs: &'a [OwnedEventId],

	/// Only the room's current state refused it, so a sticky event waits on a
	/// change to that state (MSC4354).
	pub(super) withhold: bool,

	/// The missing event whose arrival triggers another look at this redaction,
	/// when nothing else refuses it (MSC1659).
	pub(super) awaits: Option<&'a EventId>,
}

/// Commits a soft-failed event's verdict in one write.
///
/// An empty `leafs` keeps the stored forward extremities rather than let the
/// event empty them; a later accepted event heals them. The room is read again
/// under its state lock first: a verdict reached before the lock, as a policy
/// server's is, may find the room deleted meanwhile, its rows already swept.
///
/// # Errors
///
/// A room whose short ID cannot be read, or a failed read of the stored forward
/// extremities, returns its error with nothing of the write committed.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn record_soft_failed(
	&self,
	Verdict {
		pdu,
		before: (shorteventid, before),
		leafs,
		withhold,
		awaits,
	}: Verdict<'_>,
	state_lock: &RoomMutexGuard,
) -> Result {
	let (room_id, event_id) = (pdu.room_id(), pdu.event_id());

	self.services
		.short
		.get_shortroomid(room_id)
		.await?;

	let state = &self.services.state;
	let metadata = &self.services.pdu_metadata;
	let sticky = &self.services.sticky;
	let band = leafs.iter().map(Borrow::borrow);
	let txn = self.services.db.txn();
	let txn = match leafs {
		| [] => txn,
		| _ =>
			state
				.stage_forward_extremities(txn, room_id, band, state_lock)
				.await?,
	};

	let candidate = withhold
		.then_async(|| sticky.prepare_withhold(room_id, pdu))
		.await
		.flatten();

	let (txn, before, count) = self
		.services
		.manifold
		.stage_before_state(txn, before);

	let txn = state.stage_event_state(txn, shorteventid, before, None);
	let txn = metadata.stage_referenced(txn, room_id, pdu.prev_events());
	let txn = metadata.stage_soft_failed(txn, event_id);

	let txn = candidate
		.into_iter()
		.fold(txn, |txn, candidate| sticky.stage_withhold(txn, event_id, candidate));

	let timeline = &self.services.timeline;

	awaits
		.into_iter()
		.fold(txn, |txn, target| timeline.stage_pending(txn, room_id, target, event_id))
		.execute();

	drop(count);

	Ok(())
}
