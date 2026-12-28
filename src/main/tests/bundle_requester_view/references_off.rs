//! References while their bundling is off, as it is by default.
//!
//! The binary sets no relation setting but the thread search limit.

use serde_json::json;
use tuwunel_core::Result;

use super::{assert_summary, client::Client, reference};

/// Neither an event nor its thread's latest reply carries a reference list.
///
/// The thread summary must still be there, or its latest reply proves nothing.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn references_off(visible: &Client<'_>) -> Result {
	let room = visible
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let root = visible
		.send_text(&room, "off-root", "root")
		.await?;

	let latest = visible.reply(&room, "off-reply", &root).await?;

	reference(visible, &room, "off-root-reference", &root).await?;
	reference(visible, &room, "off-reply-reference", &latest).await?;

	let served = visible.event(&room, &root).await?;

	assert_summary(&served, &latest, 1, "/event");
	assert!(!served.to_string().contains("m.reference"), "a list was bundled: {served}");

	Ok(())
}
