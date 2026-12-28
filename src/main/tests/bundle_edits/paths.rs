//! One event as every client endpoint that bundles edits serves it.
//!
//! An expected edit is compared with the edit as `/event` serves it on its own,
//! so a bundled copy that lacks a member or names no room fails.

use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	ruma::{EventId, RoomId},
	utils::OptionExt,
};

use super::{client::Client, obligations::drained};

pub(super) const OWN_EDIT: &str = "/unsigned/m.relations/m.replace";

pub(super) const LATEST_EDIT: &str =
	"/unsigned/m.relations/m.thread/latest_event/unsigned/m.relations/m.replace";

const SHARED: [&str; 5] = ["content", "event_id", "origin_server_ts", "sender", "type"];

pub(super) type Served = (&'static str, Value);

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

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn single(&self, room: &RoomId, event_id: &EventId) -> Result<Value> {
	self.get(&format!("rooms/{room}/event/{event_id}"))
		.await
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

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn everywhere(&self, room: &RoomId, event_id: &EventId, term: &str) -> Result<[Served; 7]> {
	let event = self.single(room, event_id).await?;
	let context = self.around(room, event_id).await?;
	let messages = self.messages(room).await?;
	let threads = self.threads(room, 50, None).await?;

	// A send can return before its search rows are written.
	drained(self.services).await;

	let search = json!({ "search_categories": { "room_events": {
		"search_term": term,
		"filter": { "rooms": [room], "limit": 50 },
	} } });

	let search = self.post("search", &search).await?;
	let results: Value = search["search_categories"]["room_events"]["results"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|found| found["result"].clone())
		.collect();

	let sync = self.room_sync("join", room).await?;
	let room = room.as_str();
	let sliding = json!({ "room_subscriptions": {
		room: { "timeline_limit": 50, "required_state": [] },
	} });

	let sliding = self.sliding_sync(None, 0, &sliding).await?;
	let sliding = &sliding["rooms"][room]["timeline"];

	Ok([
		("/event", event),
		("/context", context),
		found("/messages", &messages["chunk"], event_id)?,
		found("/threads", &threads["chunk"], event_id)?,
		found("/search", &results, event_id)?,
		found("/sync", &sync, event_id)?,
		found("sliding sync", sliding, event_id)?,
	])
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn around(&self, room: &RoomId, event_id: &EventId) -> Result<Value> {
	let path = format!("rooms/{room}/context/{event_id}?limit=0");
	let mut context = self.get(&path).await?;

	Ok(context["event"].take())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn messages(&self, room: &RoomId) -> Result<Value> {
	self.get(&format!("rooms/{room}/messages?dir=b&limit=50"))
		.await
}

/// The timeline of a room in one section of an initial `/sync`.
///
/// The section is `join` or `leave`, a left room being asked for by the filter.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn room_sync(&self, section: &str, room: &RoomId) -> Result<Value> {
	let filter = json!({ "room": { "include_leave": true, "timeline": { "limit": 50 } } });
	let sync = self
		.get(&format!("sync?timeout=0&filter={filter}"))
		.await?;

	Ok(sync["rooms"][section][room.as_str()]["timeline"]["events"].clone())
}

/// Picks one event out of a list an endpoint served.
///
/// A list without it is a test failure, so the error names the endpoint.
pub(super) fn found(path: &'static str, events: &Value, event_id: &EventId) -> Result<Served> {
	events
		.as_array()
		.into_iter()
		.flatten()
		.find(|event| event["event_id"] == event_id.as_str())
		.map(|event| (path, event.clone()))
		.ok_or_else(|| err!("{path} omitted {event_id}: {events}"))
}
