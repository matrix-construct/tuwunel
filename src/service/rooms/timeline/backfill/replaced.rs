//! Names the membership a backfilled membership change replaced.
//!
//! Backfill computes no state, so the replaced event comes from the change's own
//! `auth_events`, where the spec has a member event cite its target's current
//! membership. Clients read a rename, a kick or an unban from it.

use std::pin::pin;

use futures::StreamExt;
use ruma::{CanonicalJsonObject, EventId, UserId};
use tuwunel_core::{
	Result, implement,
	utils::{IterStream, result::NotFound},
	warn,
};
use tuwunel_matrix::{PduEvent, event::Event};

use crate::rooms::timeline::append::with_prev_unsigned;

/// Fills a backfilled member event's `unsigned` from the membership it
/// replaced, as an append does; any other event keeps its JSON.
///
/// A redaction pending for the replaced event applies before its content is
/// copied: history arrives newest first, so a redaction can precede its target.
/// When the replaced event or its pending redactions cannot be read, the fields
/// are left out, never filled from an unredacted copy, and the event is still
/// placed.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn with_replaced_member(
	&self,
	pdu: &PduEvent,
	json: CanonicalJsonObject,
) -> Result<CanonicalJsonObject> {
	let Some(replaced) = self.replaced_member(pdu).await else {
		return Ok(json);
	};

	let redacted = self
		.redacted_by_pending(&replaced)
		.await
		.inspect_err(|error| {
			warn!(
				event_id = %pdu.event_id(),
				replaced = %replaced.event_id(),
				%error,
				"Replaced membership left out: its pending redactions cannot be read."
			);
		});

	let Ok(redacted) = redacted else {
		return Ok(json);
	};

	with_prev_unsigned(json, redacted.as_ref().or(Some(&replaced)))
}

/// The membership a member event replaced: the member event for the same user
/// among those it cites as authorization.
///
/// A kick also cites its sender's own membership, so the state key decides.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn replaced_member(&self, pdu: &PduEvent) -> Option<PduEvent> {
	let user_id = pdu.member_target()?;
	let cited = pdu
		.auth_events()
		.stream()
		.filter_map(|id| self.cited_member(id, user_id));

	pin!(cited).next().await
}

#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn cited_member(&self, id: &EventId, user_id: &UserId) -> Option<PduEvent> {
	self.get_pdu(id)
		.await
		.optional()
		.inspect_err(|error| warn!(%id, %error, "Unreadable authorization event."))
		.ok()
		.flatten()
		.filter(|cited| cited.member_target() == Some(user_id))
}
