//! An ignored user's state event inside a thread.
//!
//! `/relations` delivers it as an event of the room, and the thread's summary
//! aggregates without it, so the two are compared.

use serde_json::json;
use tuwunel_core::Result;

use super::{assert_summary, chunk_ids, client::Client};

/// MSC3856: a thread summary neither shows nor counts a state event an ignored
/// user sent, though `/relations` still lists it.
///
/// The text exempts state events from being withheld, not from being left out
/// of an aggregation.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn ignored_state_reply(
	reader: &Client<'_>,
	ignored: &Client<'_>,
	visible: &Client<'_>,
) -> Result {
	let open_state = json!({
		"preset": "public_chat",
		"power_level_content_override": { "state_default": 0 },
	});

	let room = visible.create_room(&open_state).await?;

	reader.act(&room, "join").await?;
	ignored.act(&room, "join").await?;

	let root = visible
		.send_text(&room, "state-root", "root of a state reply")
		.await?;

	let shown = visible.reply(&room, "state-shown", &root).await?;
	let relating = json!({ "m.relates_to": { "rel_type": "m.thread", "event_id": root } });
	let hidden = ignored
		.put_state(&room, "org.example.threaded", "", &relating)
		.await?;

	assert_summary(&reader.event(&room, &root).await?, &shown, 1, "the ignoring user's");
	assert_summary(&visible.event(&room, &root).await?, &hidden, 2, "another member's");

	let listed = reader
		.relations(&room, &root, "/m.thread")
		.await?;

	assert_eq!(chunk_ids(&listed)?, [hidden.as_str(), shown.as_str()], "/relations");

	Ok(())
}
