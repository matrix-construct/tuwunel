//! One event as every client endpoint that bundles edits serves it.
//!
//! An expected edit is compared with the edit as `/event` serves it on its own,
//! so a bundled copy that lacks a member or names no room fails.

use serde_json::Value;
use tuwunel_core::{
	Result, implement,
	ruma::{EventId, RoomId},
	utils::OptionExt,
};

use super::{client::Client, served::Served};

pub(super) const OWN_EDIT: &str = "/unsigned/m.relations/m.replace";

pub(super) const LATEST_EDIT: &str =
	"/unsigned/m.relations/m.thread/latest_event/unsigned/m.relations/m.replace";

const SHARED: [&str; 5] = ["content", "event_id", "origin_server_ts", "sender", "type"];

/// Fails unless every endpoint serves the thread root `event_id` with the whole
/// edit `expected` at `pointer`, or with none there.
///
/// The endpoints are `/event`, `/context`, `/messages`, `/threads`, `/search` and
/// both syncs. `term` is a word of the root's body, for the search.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn expect_everywhere(
	&self,
	room: &RoomId,
	(event_id, term): (&EventId, &str),
	pointer: &str,
	expected: Option<&EventId>,
) -> Result {
	let edit = self.whole(room, expected).await?;

	for served in self.everywhere(room, event_id, term).await? {
		expect_edit(&served, pointer, edit.as_ref());
	}

	Ok(())
}

/// Fails unless `/event` serves an event with the whole edit `expected`, or
/// with none.
///
/// One endpoint suffices where a case tests which edit counts, since all share
/// the bundler.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn expect_on_event(
	&self,
	room: &RoomId,
	event_id: &EventId,
	expected: Option<&EventId>,
) -> Result {
	let edit = self.whole(room, expected).await?;
	let event = self.single(room, event_id).await?;

	expect_edit(&("/event", event), OWN_EDIT, edit.as_ref());

	Ok(())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn whole(&self, room: &RoomId, edit: Option<&EventId>) -> Result<Option<Value>> {
	edit.map_async(|edit| self.single(room, edit))
		.await
		.transpose()
}

/// Fails unless a served event carries `edit` at `pointer`, or nothing there.
///
/// # Panics
///
/// When another edit is bundled, or a member of the right one is missing.
pub(super) fn expect_edit(served: &Served, pointer: &str, edit: Option<&Value>) {
	let (path, event) = served;
	let bundled = event.pointer(pointer);

	let Some(edit) = edit else {
		assert!(bundled.is_none(), "{path}: an edit was bundled at {pointer}: {event}");
		return;
	};

	let Some(bundled) = bundled else {
		panic!("{path}: no edit at {pointer}: {event}");
	};

	for member in SHARED {
		assert_eq!(bundled[member], edit[member], "{path}: {member} at {pointer}");
	}

	// Only the two syncs serve events in the form without a room.
	let room_id = match path.ends_with("sync") {
		| true => &Value::Null,
		| false => &edit["room_id"],
	};

	assert_eq!(bundled["room_id"], *room_id, "{path}: room_id at {pointer}");
}
