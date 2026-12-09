use futures::TryFutureExt;
use tuwunel_core::{
	Err, Result, err, info,
	utils::{TryReadyExt, stream::TryBroadbandExt},
	warn,
};
use tuwunel_matrix::{event::Event, pdu::PduEvent, room_version::rules as room_rules};

use super::{
	markers::{self, Marker},
	rebuild_thread_summaries,
	tally::Restores,
};
use crate::{
	Services,
	integrity::redactions::{Redaction, Unparsable, records_by_reference, redactions},
};

/// Stamped once the timeline has been checked for redactions applied without
/// being recorded.
pub(crate) const MARKER: &Marker =
	&Marker::new("restore_foreign_redactions", markers::COMPATIBLE);

/// Records each applied redaction that a foreign database left unrecorded on
/// the event it redacted.
///
/// Some origin releases keep only a reference to the redaction on the redacted
/// event, both when redacting and in a rewrite of every stored row, so on this
/// server the event reads as unredacted while its content is already gone.
/// Every stored redaction event is matched to its target, which is rewritten in
/// the form a redaction on this server leaves; thread summaries are then
/// rebuilt, also after a start that restored everything before being stopped,
/// so a redacted reply leaves its root's summary.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn restore_redactions(services: &Services) -> Result {
	if !records_by_reference(services).await? {
		return Ok(());
	}

	let cork = services.db.cork_and_sync();

	// Redactions of one target can race, but each restore takes the room's lock
	// and decides again under it.
	let Restores { restored, skipped, failed, unreadable } = redactions(services)
		.broad_and_then(async |redaction| Ok(restore(services, redaction).await))
		.ready_try_fold(Restores::default(), |tally, outcome| Ok(tally.record(&outcome)))
		.await?;

	drop(cork);

	info!(
		%restored,
		%skipped,
		%failed,
		%unreadable,
		"Restored redactions a foreign database left unrecorded"
	);

	if unreadable > 0 {
		return Err!(Database("{unreadable} redactions could not be read"));
	}

	rebuild_thread_summaries(services).await?;

	Ok(())
}

/// Records one redaction on its target, reporting whether the target was
/// rewritten.
///
/// A failure, including a redaction that does not parse, is logged and returned
/// for the walk to count.
async fn restore(services: &Services, redaction: Redaction) -> Result<bool> {
	let redaction = match redaction {
		| Ok(redaction) => redaction,
		| Err(Unparsable { error, .. }) => {
			let error = err!(Database("unparsable redaction event: {error}"));

			warn!(%error, "A stored redaction event could not be read");
			return Err(error);
		},
	};

	restore_target(services, &redaction)
		.inspect_err(|error| {
			warn!(event_id = %redaction.event_id(), %error, "A redaction could not be restored");
		})
		.await
}

async fn restore_target(services: &Services, redaction: &PduEvent) -> Result<bool> {
	let room_id = redaction.room_id();
	let room_version = services.state.get_room_version(room_id).await?;
	let rules = room_rules(&room_version)?;
	let Some(target) = redaction.redacts_id(&rules) else {
		return Ok(false);
	};

	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.timeline
		.restore_redaction(&target, redaction, &rules.redaction, &state_lock)
		.await
}
