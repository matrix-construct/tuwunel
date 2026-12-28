//! The list of references an event is served with.
//!
//! A list stands on the event itself or on its thread's latest reply, and each
//! place has a pointer here.

use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{OwnedEventId, RoomId},
};

use super::{client::Client, served::Served};

pub(super) const OWN: &str = "/unsigned/m.relations/m.reference";

pub(super) const LATEST: &str =
	"/unsigned/m.relations/m.thread/latest_event/unsigned/m.relations/m.reference";

/// Fails unless `/event` serves an event with exactly `expected` as its
/// references.
///
/// One endpoint suffices where a case tests which references count, since all
/// share the bundler.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn expect_listed(
	&self,
	room: &RoomId,
	event_id: &OwnedEventId,
	expected: &[&OwnedEventId],
) -> Result {
	let event = self.single(room, event_id).await?;

	expect_references(&("/event", event), OWN, expected);

	Ok(())
}

/// Fails unless a served event carries the summary of `expected` at `pointer`.
///
/// The summary is compared whole and in order. With nothing expected there must
/// be none.
///
/// # Panics
///
/// When the summary differs, or stands where none is expected.
#[track_caller]
pub(super) fn expect_references(
	(path, event): &Served,
	pointer: &str,
	expected: &[&OwnedEventId],
) {
	let chunk: Vec<Value> = expected
		.iter()
		.map(|event_id| json!({ "event_id": event_id }))
		.collect();

	let summary = expected
		.first()
		.map(|_| json!({ "chunk": chunk }));

	assert_eq!(event.pointer(pointer), summary.as_ref(), "{path}: {pointer}");
}
