use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{OwnedEventId, RoomId},
};

use super::{
	client::{Client, accepted, field},
	refused::refused,
};

const REACTION: &str = "m.reaction";
const CUSTOM: &str = "org.example.vote";

/// MSC2677: a user annotates an event once with each event type and key.
///
/// The same key under another type, another key, another user's annotation, one
/// without a key and one sent after the first was redacted are all accepted. A
/// child of another relation type never counts, though it carries the key.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn duplicate_annotations(client: &Client<'_>, other: &Client<'_>) -> Result {
	let room = client
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	other.act(&room, "join").await?;

	let root = client
		.send_text(&room, "annotated-root", "root")
		.await?;

	let annotation =
		|key: &str| json!({ "rel_type": "m.annotation", "event_id": root, "key": key });

	let keyless = json!({ "rel_type": "m.annotation", "event_id": root });
	let reference = json!({ "rel_type": "m.reference", "event_id": root, "key": "a" });

	for kind in [REACTION, CUSTOM] {
		let txn = |name: &str| format!("{name}-{kind}");

		// Sent first, so a check of the key alone would refuse the annotation.
		client
			.relate(&room, kind, &txn("reference"), &reference)
			.await?;

		let first = client
			.relate(&room, kind, &txn("first"), &annotation("a"))
			.await?;

		let repeated = client
			.try_relate(&room, kind, &txn("repeated"), &annotation("a"))
			.await?;

		refused(repeated, StatusCode::BAD_REQUEST, "M_DUPLICATE_ANNOTATION").await?;

		other
			.relate(&room, kind, &txn("other"), &annotation("a"))
			.await?;

		client
			.redact(&room, &first, &txn("redaction"))
			.await?;

		client
			.relate(&room, kind, &txn("again"), &annotation("a"))
			.await?;

		client
			.relate(&room, kind, &txn("another"), &annotation("b"))
			.await?;

		for name in ["keyless", "keyless-again"] {
			client
				.relate(&room, kind, &txn(name), &keyless)
				.await?;
		}
	}

	Ok(())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn relate(
	&self,
	room_id: &RoomId,
	kind: &str,
	txn_id: &str,
	relates_to: &Value,
) -> Result<OwnedEventId> {
	let sent = self
		.try_relate(room_id, kind, txn_id, relates_to)
		.await?;

	let sent = accepted(sent).await?;
	let event_id = field(&sent, "event_id")?.try_into()?;

	Ok(event_id)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn try_relate(
	&self,
	room_id: &RoomId,
	kind: &str,
	txn_id: &str,
	relates_to: &Value,
) -> Result<Response> {
	let url = self.url(&format!("rooms/{room_id}/send/{kind}/{txn_id}"));
	let content = json!({ "m.relates_to": relates_to });

	self.request(Method::PUT, &url, &content).await
}
