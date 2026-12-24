use ruma::{CanonicalJsonObject, CanonicalJsonValue, RoomVersionId, owned_event_id};
use serde_json::json;

use super::{super::Pdu, reference_ids};
use crate::pdu::{format::tests::object, into_outgoing_federation};

/// A room version 1 or 2 event as its origin signed it and an import stores it.
fn legacy_event() -> CanonicalJsonObject {
	object(json!({
		"event_id": "$e:origin.test", "type": "m.room.message", "room_id": "!r:origin.test",
		"sender": "@a:origin.test", "origin": "origin.test", "content": {"body": "hi"},
		"depth": 3, "origin_server_ts": 1, "hashes": {"sha256": ""},
		"prev_events": [["$p:origin.test", {"sha256": "cHJldmlvdXM"}]],
		"auth_events": [
			["$c:origin.test", {"sha256": "Y3JlYXRl"}],
			["$m:origin.test", {"sha256": "bWVtYmVy"}],
		],
	}))
}

#[test]
fn a_stored_reference_with_hashes_is_served_as_signed() {
	let event = legacy_event();

	for version in [RoomVersionId::V1, RoomVersionId::V2] {
		assert_eq!(into_outgoing_federation(event.clone(), &version), event, "{version}");
	}
}

#[test]
fn pdu_reads_both_reference_forms() {
	let legacy = legacy_event();
	let mut bare = legacy.clone();

	bare.insert("prev_events".into(), vec!["$p:origin.test".into()].into());

	for event in [legacy, bare] {
		let pdu = Pdu::from_object(event).expect("valid PDU");

		assert_eq!(pdu.prev_events.as_slice(), [owned_event_id!("$p:origin.test")]);
		assert_eq!(pdu.auth_events.len(), 2);
	}

	let mut broken = legacy_event();
	let empty: CanonicalJsonValue = Vec::new().into();

	broken.insert("prev_events".into(), vec![empty].into());
	Pdu::from_object(broken).expect_err("a pair without an event ID");
}

#[test]
fn reference_ids_reads_both_forms() {
	let event = legacy_event();
	let ids: Vec<_> = reference_ids(event.get("auth_events")).collect();

	assert_eq!(ids, ["$c:origin.test", "$m:origin.test"]);

	let bare: CanonicalJsonValue = vec!["$x".into(), CanonicalJsonValue::Null].into();

	assert_eq!(reference_ids(Some(&bare)).collect::<Vec<_>>(), ["$x"]);
	assert_eq!(reference_ids(None).count(), 0);
}
