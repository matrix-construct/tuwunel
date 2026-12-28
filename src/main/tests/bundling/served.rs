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
/// syncs, whose sections are limited. `term` is a word of the root's body, for
/// the search.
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

	let [(_, sync), (_, sliding)] = self
		.synced(room, one_short(&messages["chunk"]), None)
		.await?;

	assert!(limited(&sync), "/sync left no event out: {sync}");
	assert!(limited(&sliding), "sliding sync left no event out: {sliding}");

	Ok([
		("/event", event),
		("/context", context),
		found("/messages", &messages["chunk"], event_id)?,
		found("/threads", &threads["chunk"], event_id)?,
		found("/search", &results, event_id)?,
		found("/sync", &sync["events"], event_id)?,
		found("sliding sync", &sliding["events"], event_id)?,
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

/// The events of a left room in an initial `/sync` that leaves its first one
/// out.
///
/// The section is limited, so its events carry all their aggregations.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn left_sync(&self, room: &RoomId) -> Result<Value> {
	let messages = self.messages(room).await?;
	let mut left = self
		.section("leave", room, one_short(&messages["chunk"]), None)
		.await?;

	assert!(limited(&left), "the left room's /sync left no event out: {left}");

	let events = left["events"].take();

	Ok(events)
}

/// A joined room's timeline in both syncs, with the `events` and `limited`
/// members of `/sync` in each.
///
/// `/sync` resumes at `since` if there is one, and sliding sync always starts
/// anew. An initial `/sync` reports every joined room as limited.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn synced(
	&self,
	room: &RoomId,
	limit: usize,
	since: Option<&str>,
) -> Result<[Served; 2]> {
	let sync = self.section("join", room, limit, since).await?;
	let room = room.as_str();
	let sliding = json!({ "room_subscriptions": {
		room: { "timeline_limit": limit, "required_state": [] },
	} });

	let sliding = self.sliding_sync(None, 0, &sliding).await?;
	let sliding = &sliding["rooms"][room];
	let sliding = json!({ "events": sliding["timeline"], "limited": sliding["limited"] });

	Ok([("/sync", sync), ("sliding sync", sliding)])
}

/// A room's timeline in one section of a `/sync` response.
///
/// The section is `join` or `leave`, a left room being asked for by the filter.
/// Without `since` the sync is an initial one.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn section(
	&self,
	section: &str,
	room: &RoomId,
	limit: usize,
	since: Option<&str>,
) -> Result<Value> {
	let filter = json!({ "room": { "include_leave": true, "timeline": { "limit": limit } } });
	let since = since
		.map(|since| format!("&since={since}"))
		.unwrap_or_default();

	let mut sync = self
		.get(&format!("sync?timeout=0&filter={filter}{since}"))
		.await?;

	let timeline = sync["rooms"][section][room.as_str()]["timeline"].take();

	Ok(timeline)
}

/// Where this user's next `/sync` resumes.
///
/// Given as `since`, it makes that sync hold only what comes after this call.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn position(&self) -> Result<String> {
	let sync = self.get("sync?timeout=0").await?;

	sync["next_batch"]
		.as_str()
		.map(ToOwned::to_owned)
		.ok_or_else(|| err!("sync response without a position: {sync}"))
}

/// A timeline limit that leaves out the first event of a room's whole history.
///
/// A sync asked for that many events must report its section as limited.
fn one_short(history: &Value) -> usize {
	history
		.as_array()
		.map_or(0, Vec::len)
		.saturating_sub(1)
}

/// Whether a sync reported a room's timeline as limited.
///
/// The member may be left out of one that is not.
pub(crate) fn limited(timeline: &Value) -> bool { timeline["limited"].as_bool().unwrap_or(false) }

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
