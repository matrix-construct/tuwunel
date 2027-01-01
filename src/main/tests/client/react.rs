//! Reactions for the tests that declare this module by path.
//!
//! It stands apart from the client harness so that only a binary declaring it
//! compiles it. A binary declaring it also declares the client harness and its
//! PUT and event modules, whose `Client` and `put_event` it builds on.

use serde_json::json;
use tuwunel_core::{
	Result, implement,
	ruma::{EventId, OwnedEventId, RoomId},
};

use super::client::Client;

/// React to an event as this user and return the reaction's ID.
///
/// The transaction ID names the reaction, and the key is what the user reacts
/// with. A refusal is the error.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn react(
	&self,
	room_id: &RoomId,
	txn_id: &str,
	target: &EventId,
	key: &str,
) -> Result<OwnedEventId> {
	let path = format!("rooms/{room_id}/send/m.reaction/{txn_id}");
	let relation = json!({ "rel_type": "m.annotation", "event_id": target, "key": key });

	self.put_event(&path, &json!({ "m.relates_to": relation }))
		.await
}
