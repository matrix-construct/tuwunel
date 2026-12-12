//! Room state writes for the tests that declare this module by path.
//!
//! It stands apart from the client harness so that only a binary declaring it
//! compiles it. A binary declaring it also declares the client harness.

use reqwest::{Method, Response};
use serde_json::Value;
use tuwunel_core::{
	Result, implement,
	ruma::{OwnedEventId, RoomId},
};

use super::client::{Client, accepted, field};

/// Put one room state event as this user and return the event's ID.
///
/// An empty state key addresses the event type's only entry. A non-success
/// status is the error.
#[implement(Client, params = "<'_>")]
pub(crate) async fn put_state(
	&self,
	room: &RoomId,
	event_type: &str,
	state_key: &str,
	content: &Value,
) -> Result<OwnedEventId> {
	let response = self
		.put_state_response(room, event_type, state_key, content)
		.await?;

	let response = accepted(response).await?;

	Ok(field(&response, "event_id")?.try_into()?)
}

/// Put one room state event as this user and return the raw response.
///
/// The caller judges the response status and body.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn put_state_response(
	&self,
	room: &RoomId,
	event_type: &str,
	state_key: &str,
	content: &Value,
) -> Result<Response> {
	let path = format!("rooms/{room}/state/{event_type}/{state_key}");

	self.request(Method::PUT, &self.url(&path), content)
		.await
}
