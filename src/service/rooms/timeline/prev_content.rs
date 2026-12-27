//! Restores the previous state a stored state event lost, in the form an
//! append writes it.
//!
//! Clients read a state change from the previous content and sender in an
//! event's `unsigned`. The restore fills them through the append's own
//! function, so a restored row equals one appended here from the same replaced
//! event.

use ruma::{CanonicalJsonObject, CanonicalJsonValue, EventId};
use tuwunel_core::{Result, implement, utils::result::NotFound};
use tuwunel_matrix::{event::Event, pdu::PduEvent};

use super::{RoomMutexGuard, append::with_prev_unsigned};

/// Puts back the previous content and sender a stored state event lost.
///
/// A database migrated from another implementation can hold state events
/// whose `unsigned` names the replaced event in `replaces_state` but has no
/// `prev_content`. Such a row is rewritten with the `prev_content`,
/// `prev_sender` and `replaces_state` an append here writes, all read from the
/// replaced event as stored now, which must share the row's room, type and
/// state key. Returns whether the row was rewritten. A replaced event whose
/// content is not an object is an error, and the row stays as it is.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, _state_lock))]
pub async fn restore_prev_content(
	&self,
	event_id: &EventId,
	_state_lock: &RoomMutexGuard,
) -> Result<bool> {
	let Some(pdu_id) = self.get_pdu_id(event_id).await.optional()? else {
		return Ok(false);
	};

	let pdu = self.get_pdu_json_from_id(&pdu_id).await?;
	let Some(replaced) = lost_prev_content(&pdu) else {
		return Ok(false);
	};

	let Some(replaced) = self.get_pdu(replaced).await.optional()? else {
		return Ok(false);
	};

	if !replaces(&pdu, &replaced) {
		return Ok(false);
	}

	// An append leaves out content it cannot read; a restore without it has failed.
	replaced.get_content::<CanonicalJsonObject>()?;

	let pdu = with_prev_unsigned(pdu, Some(&replaced));

	self.replace_pdu(&pdu_id, &pdu)
		.await
		.map(|()| true)
}

fn lost_prev_content(pdu: &CanonicalJsonObject) -> Option<&EventId> {
	pdu.get("unsigned")
		.filter(|_| pdu.contains_key("state_key"))
		.and_then(CanonicalJsonValue::as_object)
		.filter(|unsigned| !unsigned.contains_key("prev_content"))
		.and_then(|unsigned| unsigned.get("replaces_state"))
		.and_then(CanonicalJsonValue::as_str)
		.map(<&EventId>::try_from)
		.and_then(Result::ok)
}

fn replaces(pdu: &CanonicalJsonObject, replaced: &PduEvent) -> bool {
	let field = |key: &str| pdu.get(key).and_then(CanonicalJsonValue::as_str);

	field("room_id") == Some(replaced.room_id().as_str())
		&& field("type") == Some(&*replaced.kind().to_cow_str())
		&& field("state_key").is_some_and(|state_key| replaced.state_key() == Some(state_key))
}

#[cfg(test)]
mod tests {
	use ruma::{UserId, event_id, room_id};
	use serde_json::{Value as JsonValue, from_value, json};

	use super::*;
	use crate::test_utils::{alice, bob, pdu_json, with_field, with_state_key};

	#[test]
	fn lost_previous_content_names_the_replaced_event() {
		let lost = object(json!({
			"state_key": "",
			"unsigned": { "replaces_state": "$old:localhost" },
		}));

		let kept = object(json!({
			"state_key": "",
			"unsigned": { "replaces_state": "$old:localhost", "prev_content": {} },
		}));

		let first = object(json!({ "state_key": "", "unsigned": {} }));
		let stateless = object(json!({ "unsigned": { "replaces_state": "$old:localhost" } }));
		let non_object_unsigned =
			object(json!({ "state_key": "", "unsigned": "$old:localhost" }));

		let invalid = object(json!({ "state_key": "", "unsigned": { "replaces_state": "old" } }));

		assert_eq!(lost_prev_content(&lost), Some(event_id!("$old:localhost")));
		assert!(lost_prev_content(&kept).is_none());
		assert!(lost_prev_content(&first).is_none());
		assert!(lost_prev_content(&stateless).is_none());
		assert!(lost_prev_content(&non_object_unsigned).is_none());
		assert!(lost_prev_content(&invalid).is_none());
	}

	#[test]
	fn replaced_event_shares_room_type_and_state_key() {
		let replaced = pdu(topic(event_id!("$old:localhost"), alice(), "one"));
		let row = || topic(event_id!("$new:localhost"), bob(), "two");

		let elsewhere = with_field(row(), "room_id", json!("!other:localhost"));
		let renamed = with_field(row(), "type", json!("m.room.name"));
		let keyed = with_state_key(row(), "@bob:localhost");
		let numbered = with_field(row(), "state_key", json!(1));
		let unkeyed = topic(event_id!("$old:localhost"), alice(), "one");
		let unkeyed = pdu(with_field(unkeyed, "state_key", JsonValue::Null));

		assert!(replaces(&object(row()), &replaced));
		assert!(!replaces(&object(elsewhere), &replaced));
		assert!(!replaces(&object(renamed), &replaced));
		assert!(!replaces(&object(keyed), &replaced));
		assert!(!replaces(&object(numbered), &unkeyed));
	}

	#[test]
	fn restored_row_matches_a_native_append() {
		let replaced = pdu(topic(event_id!("$old:localhost"), alice(), "one"));
		let row = || topic(event_id!("$new:localhost"), bob(), "two");
		let lost = json!({ "transaction_id": "txn", "replaces_state": "$old:localhost" });

		let appended = object(with_field(row(), "unsigned", json!({ "transaction_id": "txn" })));
		let stripped = object(with_field(row(), "unsigned", lost));

		assert_eq!(lost_prev_content(&stripped), Some(replaced.event_id()));

		let native = with_prev_unsigned(appended, Some(&replaced));
		let restored = with_prev_unsigned(stripped, Some(&replaced));

		let transaction_id = restored
			.get("unsigned")
			.and_then(CanonicalJsonValue::as_object)
			.and_then(|unsigned| unsigned.get("transaction_id"));

		assert_eq!(restored, native);
		assert_eq!(transaction_id, Some(&CanonicalJsonValue::String("txn".into())));
	}

	fn topic(event_id: &EventId, sender: &UserId, topic: &str) -> JsonValue {
		let room_id = room_id!("!prev:localhost");
		let content = json!({ "topic": topic });

		with_state_key(pdu_json(event_id, room_id, sender, "m.room.topic", &content), "")
	}

	fn pdu(value: JsonValue) -> PduEvent { from_value(value).expect("stored event") }

	fn object(value: JsonValue) -> CanonicalJsonObject {
		from_value(value).expect("canonical JSON object")
	}
}
