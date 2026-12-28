//! Which of several valid edits is the newest.
//!
//! Timestamps decide first and event IDs between equal ones; a redaction takes an
//! edit out of the running.

use tuwunel_core::{
	Err, Result,
	ruma::{EventId, OwnedEventId, RoomId},
};

use super::{Cast, edit, text, write};

/// Of edits sharing the newest timestamp, the one with the largest ID counts.
///
/// An edit with an older timestamp stands before them, and must not be compared
/// by its ID.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn ties(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let original = write(&cast.writer, &room, text(1, "tied")).await?;

	write(&cast.writer, &room, edit(2, &original)).await?;

	let largest = tied_edits(cast, &room, &original).await?;

	cast.reader
		.1
		.expect_on_event(&room, &original, Some(&largest))
		.await
}

/// Writes edits at one timestamp until the last to arrive is not the largest,
/// and returns the largest.
///
/// The IDs are hashes, so their order is chance: the first edit smaller than
/// the one before it ends the run, which leaves the largest one row deeper.
#[tracing::instrument(level = "debug", skip_all)]
async fn tied_edits(cast: &Cast<'_>, room: &RoomId, original: &EventId) -> Result<OwnedEventId> {
	let mut largest = write(&cast.writer, room, edit(3, original)).await?;

	for attempt in 0..16_u8 {
		let mut next = edit(3, original);

		next.content["attempt"] = attempt.into();

		let next = write(&cast.writer, room, next).await?;

		if next < largest {
			return Ok(largest);
		}

		largest = next;
	}

	Err!("sixteen edits arrived in the order of their IDs")
}

/// A redacted edit gives way to the one before it, and a redacted original
/// carries none.
///
/// The redaction takes the edit's index row, and the stored event is marked
/// redacted; either alone would hide the edit.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn redactions(cast: &Cast<'_>) -> Result {
	let room = cast.room().await?;
	let (writer, reader) = (&cast.writer, &cast.reader.1);
	let original = write(writer, &room, text(1, "redacted")).await?;
	let earlier = write(writer, &room, edit(2, &original)).await?;
	let newest = write(writer, &room, edit(3, &original)).await?;

	reader
		.expect_on_event(&room, &original, Some(&newest))
		.await?;

	writer
		.1
		.redact(&room, &newest, "redact-edit")
		.await?;

	reader
		.expect_on_event(&room, &original, Some(&earlier))
		.await?;

	writer
		.1
		.redact(&room, &original, "redact-original")
		.await?;

	reader
		.expect_on_event(&room, &original, None)
		.await
}
