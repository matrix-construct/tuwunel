use ruma::EventId;
use serde::Deserialize;
use tuwunel_core::Result;

use crate::pdu::{AuthEvents, deserialize_references};

#[derive(Deserialize)]
pub(super) struct AuthRefs {
	#[serde(deserialize_with = "deserialize_references")]
	pub(super) auth_events: AuthEvents,
}

/// Reads events through a copyable handle to their storage.
///
/// Callers borrow identifiers and choose the fields they need to decode.
/// Implementations apply the caller's missing-event policy.
pub trait FetchEvent: Copy + Send + Sync {
	/// Decodes an event into the requested representation.
	///
	/// Missing-event handling follows the caller's completeness policy.
	fn get<T>(self, event_id: &EventId) -> impl Future<Output = Result<T>> + Send
	where
		T: for<'de> Deserialize<'de> + Send;

	/// Checks whether an event exists without requiring a full decode.
	///
	/// Missing events yield false unless the caller requires completeness.
	fn exists(self, event_id: &EventId) -> impl Future<Output = Result<bool>> + Send;
}

#[cfg(test)]
mod tests {
	use ruma::owned_event_id;
	use serde_json::{from_value, json};

	use super::AuthRefs;

	#[test]
	fn auth_refs_reads_a_reference_with_hashes() {
		let event = json!({ "auth_events": [["$create:origin.test", { "sha256": "hash" }]] });
		let refs: AuthRefs = from_value(event).expect("valid references");

		assert_eq!(refs.auth_events.as_slice(), [owned_event_id!("$create:origin.test")]);
	}
}
