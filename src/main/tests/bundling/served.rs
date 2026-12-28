//! One event as every client endpoint that bundles aggregations serves it.
//!
//! A binary declaring it also declares the client harness with its GET and
//! thread modules, sliding sync and the obligations fixture.

use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	ruma::{EventId, RoomId},
};

use super::{client::Client, obligations::drained};

/// An endpoint and the event it served.
///
/// The endpoint names the failing path in an assertion.
pub(crate) type Served = (&'static str, Value);

/// One thread root as seven client endpoints serve it.
///
/// They are `/event`, `/context`, `/messages`, `/threads`, `/search` and both
/// syncs. `term` is a word of the root's body, for the search.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn everywhere(
	&self,
	room: &RoomId,
	event_id: &EventId,
	term: &str,
) -> Result<[Served; 7]> {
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
pub(crate) async fn single(&self, room: &RoomId, event_id: &EventId) -> Result<Value> {
	self.get(&format!("rooms/{room}/event/{event_id}"))
		.await
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn around(&self, room: &RoomId, event_id: &EventId) -> Result<Value> {
	let path = format!("rooms/{room}/context/{event_id}?limit=0");
	let mut context = self.get(&path).await?;

	let event = context["event"].take();

	Ok(event)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn messages(&self, room: &RoomId) -> Result<Value> {
	self.get(&format!("rooms/{room}/messages?dir=b&limit=50"))
		.await
}

/// The timeline of a room in one section of an initial `/sync`.
///
/// The section is `join` or `leave`, a left room being asked for by the filter.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn room_sync(&self, section: &str, room: &RoomId) -> Result<Value> {
	let filter = json!({ "room": { "include_leave": true, "timeline": { "limit": 50 } } });
	let sync = self
		.get(&format!("sync?timeout=0&filter={filter}"))
		.await?;

	let events = sync["rooms"][section][room.as_str()]["timeline"]["events"].clone();

	Ok(events)
}

/// Picks one event out of a list an endpoint served.
///
/// A list without it is a test failure, so the error names the endpoint.
pub(crate) fn found(path: &'static str, events: &Value, event_id: &EventId) -> Result<Served> {
	events
		.as_array()
		.into_iter()
		.flatten()
		.find(|event| event["event_id"].eq(event_id.as_str()))
		.map(|event| (path, event.clone()))
		.ok_or_else(|| err!("{path} omitted {event_id}: {events}"))
}
