use futures::TryFutureExt;
use ruma::{OwnedEventId, OwnedRoomId};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::from_slice;
use tuwunel_core::{
	Err, Result, err, info,
	utils::{TryReadyExt, stream::TryBroadbandExt},
	warn,
};
use tuwunel_database::KeyBuf;
use tuwunel_matrix::pdu::PduEvent;

use super::{
	markers::{self, Marker},
	tally::Restores,
};
use crate::{
	Services,
	integrity::{
		ScanExt,
		redactions::{Unparsable, records_by_reference},
	},
};

/// Stamped once the stored state events have been checked for previous state a
/// foreign database left off.
///
/// A database no origin recording redactions by reference has opened is stamped
/// without the walk.
pub(crate) const MARKER: &Marker =
	&Marker::new("restore_foreign_prev_content", markers::COMPATIBLE);

type Candidate = Result<(OwnedRoomId, OwnedEventId), Unparsable>;

/// The fields that select a stored row, read without the rest of the event.
///
/// The walk reads every timeline row, so only a row this selects pays for the
/// full parse.
#[derive(Deserialize)]
struct Probe {
	state_key: Option<IgnoredAny>,
	unsigned: Option<Previous>,
}

#[derive(Deserialize)]
struct Previous {
	replaces_state: Option<IgnoredAny>,
	prev_content: Option<IgnoredAny>,
}

/// Restores the previous content and sender of each state event a foreign
/// database stored without them.
///
/// Some origin releases stop storing the pair and remove it from every stored
/// row, keeping only `replaces_state`. A transient read failure withholds the
/// marker, while a row that does not parse is counted.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn restore_prev_content(services: &Services) -> Result {
	// The release recording redactions by reference stopped storing previous state.
	if !records_by_reference(services).await? {
		return Ok(());
	}

	let cork = services.db.cork_and_sync();

	let Restores { restored, skipped, failed, unreadable } = services.db["pduid_pdu"]
		.raw_scan()
		.scanned(&services.server)
		.ready_try_filter_map(|(key, value)| Ok(candidate(key, value)))
		.broad_and_then(async |candidate| Ok(restore(services, candidate).await))
		.ready_try_fold(Restores::default(), |tally, outcome| Ok(tally.record(&outcome)))
		.await?;

	drop(cork);

	info!(
		%restored,
		%skipped,
		%failed,
		%unreadable,
		"Restored the previous state of events a foreign database left without it"
	);

	if unreadable > 0 {
		return Err!(Database("{unreadable} state events could not be read"));
	}

	Ok(())
}

/// Restores one state event's previous state, reporting whether its row was
/// rewritten.
///
/// A failure, including a row that does not parse, is logged and returned for
/// the walk to count.
async fn restore(services: &Services, candidate: Candidate) -> Result<bool> {
	let (room_id, event_id) = candidate.map_err(|Unparsable { key, error }| {
		let error = err!(Database("unparsable state event: {error}"));

		warn!(key = %key.escape_ascii(), %error, "A stored state event could not be read");
		error
	})?;

	let state_lock = services.state.mutex.lock(&room_id).await;

	services
		.timeline
		.restore_prev_content(&event_id, &state_lock)
		.inspect_err(|error| warn!(%event_id, %error, "Previous state could not be restored"))
		.await
}

/// The room and id of the state event a timeline row holds when it lost its
/// previous state.
///
/// Any other row is `None`, as is one the probe cannot read, since nothing can
/// be restored from it. The walk counts a selected row as failed if the full
/// event does not parse.
fn candidate(key: &[u8], value: &[u8]) -> Option<Candidate> {
	from_slice(value).is_ok_and(Probe::lost).then(|| {
		from_slice(value)
			.map(|pdu: PduEvent| (pdu.room_id, pdu.event_id))
			.map_err(|error| Unparsable { key: KeyBuf::from_slice(key), error })
	})
}

impl Probe {
	fn lost(self) -> bool {
		matches!(self, Self {
			state_key: Some(_),
			unsigned: Some(Previous {
				replaces_state: Some(_),
				prev_content: None
			}),
		})
	}
}
