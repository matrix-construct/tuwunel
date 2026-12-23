//! MSC4406: an event fetched by its ID is refused as ignored only when the
//! requester ignores its sender.
//!
//! `/event`, `/context` and `/relations` name the ignored sender in their
//! refusal. An event kept back for another reason, a dummy event, is refused as
//! absent and names no sender.

use reqwest::StatusCode;
use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{EventId, RoomId, UserId},
};

use super::{Client, SENDER_IGNORED, joined_room_of, refused};

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn refusals(
	reader: &Client<'_>,
	ignored: &Client<'_>,
	ignored_id: &UserId,
	visible: &Client<'_>,
) -> Result {
	let room = joined_room_of(reader, ignored, visible).await?;
	let text = ignored
		.send_text(&room, "sender-ignored-text", "sent by an ignored sender")
		.await?;

	let dummy_path = format!("rooms/{room}/send/org.matrix.dummy_event/sender-ignored-dummy");
	let dummy = visible.put_event(&dummy_path, &json!({})).await?;
	let cases = [(&text, SENDER_IGNORED, Some(json!(ignored_id))), (&dummy, "M_NOT_FOUND", None)];

	for (event_id, errcode, sender) in cases {
		for url in by_id_urls(reader, &room, event_id) {
			let response = reader.get_url(&url).await?;
			let refusal = refused(response, StatusCode::NOT_FOUND, errcode).await?;
			let named = refusal.get("sender");

			assert_eq!(
				named,
				sender.as_ref(),
				"{url}: the refusal named the wrong sender: {refusal}"
			);
		}
	}

	Ok(())
}

fn by_id_urls(reader: &Client<'_>, room_id: &RoomId, event_id: &EventId) -> [String; 3] {
	[
		reader.url(&format!("rooms/{room_id}/event/{event_id}")),
		reader.url(&format!("rooms/{room_id}/context/{event_id}")),
		reader.client_url("v1/", &format!("rooms/{room_id}/relations/{event_id}")),
	]
}
