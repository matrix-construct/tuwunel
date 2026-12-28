use ruma::{
	RoomId, ServerName,
	events::{StateEventType, room::server_acl::RoomServerAclEventContent},
};
use serde_json::{Map, Value as JsonValue};
use tuwunel_core::{Err, Result, debug, implement, trace};
use tuwunel_matrix::Event;

#[cfg(test)]
mod tests;

/// Returns `Ok` when the room's server ACL lets the server in, or the room has
/// none.
///
/// An ACL that allows nobody refuses every server, as the spec has it. That is
/// also what a redacted one does, since redaction leaves it no `allow` list. A
/// malformed ACL is still enforced, as far as its fields can be read.
#[implement(super::Service)]
#[tracing::instrument(skip_all, level = "debug")]
pub async fn acl_check(&self, server_name: &ServerName, room_id: &RoomId) -> Result {
	let Ok(event) = self
		.services
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomServerAcl, "")
		.await
		.inspect_err(|error| trace!(%room_id, ?error, "No ACL found"))
	else {
		return Ok(());
	};

	let acl = readable_acl(event.get_content().unwrap_or_default());

	trace!(%room_id, ?acl, "ACL found");

	if acl.is_allowed(server_name) {
		trace!("server {server_name} is allowed by ACL");
		Ok(())
	} else {
		debug!("Server {server_name} was denied by room ACL in {room_id}");
		Err!(Request(Forbidden("Server was denied by room ACL")))
	}
}

/// Builds an ACL from the fields of its content, each read by itself.
///
/// Content that is not an object has none, so it comes here as an empty one.
/// The spec takes `allow_ip_literals` as `true` when it is not a boolean. A
/// list keeps the entries that are strings, and anything else in its place
/// counts as an empty list; Synapse reads them the same way.
fn readable_acl(mut content: Map<String, JsonValue>) -> RoomServerAclEventContent {
	let mut take = |field| content.remove(field).unwrap_or_default();
	let allow_ip_literals = take("allow_ip_literals")
		.as_bool()
		.unwrap_or(true);

	RoomServerAclEventContent::new(
		allow_ip_literals,
		strings(take("allow")),
		strings(take("deny")),
	)
}

fn strings(list: JsonValue) -> Vec<String> {
	let JsonValue::Array(entries) = list else {
		return Vec::new();
	};

	entries
		.into_iter()
		.filter_map(|entry| match entry {
			| JsonValue::String(entry) => Some(entry),
			| _ => None,
		})
		.collect()
}
