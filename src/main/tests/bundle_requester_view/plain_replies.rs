use serde_json::json;
use tuwunel_core::Result;

use super::{chunk_ids, client::Client};

/// MSC2675: a plain reply is no relation, so `/relations` never lists one.
///
/// Older releases indexed plain replies, and relations with a `rel_type` that is
/// not a string. Neither appears in the results, and recursion skips the reply's
/// own reaction.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn plain_replies(client: &Client<'_>) -> Result {
	let room = client
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let root = client
		.send_text(&room, "plain-root", "root")
		.await?;

	let content = json!({
		"msgtype": "m.text",
		"body": "reply",
		"m.relates_to": { "m.in_reply_to": { "event_id": root } },
	});

	let message_path = |txn: &str| format!("rooms/{room}/send/m.room.message/{txn}");
	let stored = client
		.put_event(&message_path("plain-stored"), &content)
		.await?;

	client
		.react(&room, "plain-nested", &stored, "a")
		.await?;

	client
		.put_event(&message_path("plain-new"), &content)
		.await?;

	let malformed = json!({
		"msgtype": "m.text",
		"body": "malformed",
		"m.relates_to": { "rel_type": 1, "event_id": root },
	});

	let malformed = client
		.put_event(&message_path("plain-malformed"), &malformed)
		.await?;

	let reaction = client
		.react(&room, "plain-reaction", &root, "a")
		.await?;

	let timeline = &client.services.timeline;
	let to = timeline.get_pdu_id(&root).await?.pdu_count();

	for unrelated in [&stored, &malformed] {
		let from = timeline.get_pdu_id(unrelated).await?.pdu_count();

		client
			.services
			.pdu_metadata
			.add_relation(from, to);
	}

	for query in ["", "?recurse=true"] {
		let listed = client.relations(&room, &root, query).await?;

		assert_eq!(chunk_ids(&listed)?, [reaction.as_str()], "{query}: {listed}");
	}

	Ok(())
}
