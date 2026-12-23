use ruma::{
	CanonicalJsonObject, RoomId, UserId, events::room::member::MembershipState, serde::Raw,
	server_name,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::Result;

use super::template_event;

/// Builds a resident's v11 membership template with an `unsigned` map, then
/// with a non-map `unsigned`.
///
/// The map holds keys a client reads on the event as this server's own.
pub(super) fn templates_with_unsigned(
	room_id: &RoomId,
	user_id: &UserId,
	membership: &str,
) -> impl Iterator<Item = JsonValue> {
	let planted = json!({"transaction_id": "planted", "prev_content": {"membership": "invite"}});

	[planted, json!("planted")]
		.into_iter()
		.map(move |unsigned| {
			json!({
				"type": "m.room.member", "room_id": room_id, "sender": user_id, "state_key": user_id,
				"content": {"membership": membership}, "origin_server_ts": 1, "depth": 3,
				"prev_events": ["$prev"], "auth_events": ["$auth"], "unsigned": unsigned,
			})
		})
}

/// Parses a template as the answer of the resident `example.test`.
///
/// An event under test is built from what comes back, since the builders take
/// only a checked template.
pub(super) fn parsed_template(
	template: &JsonValue,
	room_id: &RoomId,
	user_id: &UserId,
	membership: &MembershipState,
) -> Result<CanonicalJsonObject> {
	let template = Raw::<JsonValue>::new(template)?;

	template_event(template.json(), server_name!("example.test"), room_id, user_id, membership)
}
