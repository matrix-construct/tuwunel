//! Waits for an event's federation handoff to be delivered.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code. A binary declaring it also declares
//! `obligations`.

use std::time::Duration;

use futures::TryStreamExt;
use tuwunel_core::{Err, Result, ruma::EventId, utils::TryReadyExt};
use tuwunel_matrix::pdu::RawPduId;
use tuwunel_service::Services;

use super::{client::poll_until, obligations::drained};

/// Waits until every record has run and no queue row holds the event, waiting
/// or claimed by a transaction in flight.
///
/// A row goes once the transaction carrying it is answered, so by then every
/// server the event was handed to has received it. The waiting rows are read
/// before the claimed ones, so a row claimed between the two reads is still
/// seen; one moving back after a failed send could be missed, which the
/// tests' peers, accepting every transaction, never cause.
pub(crate) async fn handed_off(
	services: &Services,
	event_id: &EventId,
	deadline: Duration,
) -> Result {
	let pdu_id = services.timeline.get_pdu_id(event_id).await?;

	drained(services).await;

	let delivered = async || {
		count_rows(services, &pdu_id)
			.await
			.is_ok_and(|rows| rows == 0)
	};

	if !poll_until(deadline, delivered).await {
		return Err!("{event_id} stayed queued");
	}

	Ok(())
}

async fn count_rows(services: &Services, pdu_id: &RawPduId) -> Result<usize> {
	let rows = async |map: &str| {
		services.db[map]
			.raw_keys()
			.ready_try_filter_map(|key| Ok(key.ends_with(pdu_id.as_bytes()).then_some(())))
			.try_collect()
			.await
			.map(|rows: Vec<()>| rows.len())
	};

	let waiting = rows("servernameevent_data").await?;
	let claimed = rows("servercurrentevent_data").await?;

	Ok(waiting.saturating_add(claimed))
}
