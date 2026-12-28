//! Backfill asks a room's policy server about an event before prepending it,
//! then the antispam receivers about an event the policy server passes.
//!
//! An event either refuses is withheld. The checks a backfilled write makes
//! under its guards, that the event is still outside the timeline and that its
//! room keeps the short id it was checked under, serve the refusal's marker and
//! the prepend alike.

use futures::FutureExt;
use ruma::{CanonicalJsonObject, EventId, RoomId};
use tuwunel_core::{Result, debug, debug_warn, implement, utils::result::NotFound};
use tuwunel_matrix::{PduEvent, event::Event};

use super::Backfilled;
use crate::{
	antispam::{Refusal, RefusalKind},
	rooms::{event_handler::PolicyCheck, short::ShortRoomId, timeline::EventGuards},
};

/// Asks the policy server about a backfilled event, then the antispam
/// receivers about one it passes.
///
/// A receiver's deny counts as a refusal. A receiver that could not answer
/// gives no verdict when its callback fails closed.
#[implement(super::super::Service)]
#[tracing::instrument(skip_all, level = "debug")]
pub(super) async fn policy_check(
	&self,
	pdu: &PduEvent,
	mut json: CanonicalJsonObject,
) -> (PolicyCheck, CanonicalJsonObject) {
	let check = self
		.services
		.event_handler
		.verify_or_fetch_inbound_policy_signature(&mut json, pdu)
		.await;

	let event_check = match check {
		| PolicyCheck::Invalid | PolicyCheck::NoVerdict => None,
		| PolicyCheck::NotApplicable | PolicyCheck::Pass | PolicyCheck::Missing =>
			self.services.antispam.event_check(),
	};

	let Some(event_check) = event_check else {
		return (check, json);
	};

	let check = self
		.services
		.antispam
		.check_received_event(&event_check, pdu)
		.boxed() // size firewall
		.await
		.map_or_else(refused, |()| check);

	(check, json)
}

fn refused(Refusal { kind, .. }: Refusal) -> PolicyCheck {
	match kind {
		| RefusalKind::Denied(_) => PolicyCheck::Invalid,
		| RefusalKind::Unavailable => PolicyCheck::NoVerdict,
	}
}

/// Withholds a backfilled event its room's policy server or an antispam
/// receiver does not recommend.
///
/// A refused event is skipped. It is marked soft-failed, as the live path marks
/// one, so later offers skip it, only while it is still outside the timeline
/// and its room keeps the short id it was checked under. One without a verdict
/// stays an unmarked outlier and is asked about again when backfill offers it
/// next.
///
/// # Errors
///
/// A failed read under the refusal's guards; nothing is marked.
#[implement(super::super::Service)]
pub(super) async fn withhold(
	&self,
	pdu: &PduEvent,
	check: PolicyCheck,
	shortroomid: ShortRoomId,
) -> Result<Option<Backfilled>> {
	let (event_id, room_id) = (pdu.event_id(), pdu.room_id());

	match check {
		| PolicyCheck::NotApplicable | PolicyCheck::Pass | PolicyCheck::Missing => Ok(None),
		| PolicyCheck::Invalid => {
			self.mark_refused(room_id, event_id, shortroomid)
				.await?;

			debug_warn!(%event_id, %room_id, "Policy server or antispam refused a backfilled event");
			Ok(Some(Backfilled::Skipped))
		},
		| PolicyCheck::NoVerdict => {
			debug_warn!(%event_id, %room_id, "No policy server or antispam verdict; deferring backfill");
			Ok(Some(Backfilled::Deferred))
		},
	}
}

/// Marks a refused event soft-failed while it stays outside the timeline of the
/// room it was checked in.
///
/// The room's state lock orders the write against a room deletion, whose sweep
/// clears the room's markers, as it orders the live path's marker; the event's
/// guard, taken after it, orders the write against an acceptance. An event
/// accepted meanwhile, or whose room was deleted (and perhaps joined again)
/// while the policy server was asked, gets no marker.
///
/// # Errors
///
/// A failed read of the event's timeline mapping or the room's short id;
/// nothing is marked.
#[implement(super::super::Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub(super) async fn mark_refused(
	&self,
	room_id: &RoomId,
	event_id: &EventId,
	shortroomid: ShortRoomId,
) -> Result {
	let _state_lock = self.services.state.mutex.lock(room_id).await;
	let Some(_event) = self.lock_unplaced(event_id, None).await? else {
		return Ok(());
	};

	let unchanged = self
		.same_generation(room_id, event_id, shortroomid)
		.await?;

	if unchanged {
		self.services
			.pdu_metadata
			.mark_event_soft_failed(event_id);
	}

	Ok(())
}

/// Returns the guards of a backfilled event and of the event it redacts, if any,
/// only while the backfilled event is still outside the timeline.
///
/// A local send holds no federation mutex, so it may have appended the event
/// while backfill asked about it. The placement is read under the guard.
#[implement(super::super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub(super) async fn lock_unplaced(
	&self,
	event_id: &EventId,
	redacts: Option<&EventId>,
) -> Result<Option<EventGuards>> {
	let locked = self
		.lock_event_and_target(event_id, redacts)
		.await;

	#[cfg(test)]
	let locked = self.backfill_placement.read(locked);

	let (event, placed) = locked?;

	if placed.is_some() {
		debug!(%event_id, "Accepted while backfill checked it");
		return Ok(None);
	}

	Ok(Some(event))
}

/// Checks whether the room still has the short id backfill checked an event
/// under.
///
/// A room deleted while the event was checked has none, and one joined again
/// since has another. The caller holds a lock room deletion holds through its
/// sweeps and short id removal.
#[implement(super::super::Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub(super) async fn same_generation(
	&self,
	room_id: &RoomId,
	event_id: &EventId,
	shortroomid: ShortRoomId,
) -> Result<bool> {
	let current = self.services.short.get_shortroomid(room_id).await;

	#[cfg(test)]
	let current = self.backfill_generation.read(current);

	let current = current.present()?;

	let unchanged = current == Some(shortroomid);

	if !unchanged {
		debug!(%event_id, "Room deleted while backfill checked it");
	}

	Ok(unchanged)
}
