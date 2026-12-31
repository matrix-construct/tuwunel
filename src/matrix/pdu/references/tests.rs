use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, RoomVersionId, event_id, owned_event_id, room_id,
};
use serde_json::json;

use super::{super::Pdu, legacy_reference, reference_ids};
use crate::pdu::{format::tests::object, from_incoming_federation, into_outgoing_federation};

#[test]
fn a_stored_reference_with_hashes_is_served_as_signed() {
	let event = legacy_event();

	for version in [RoomVersionId::V1, RoomVersionId::V2] {
		assert_eq!(into_outgoing_federation(event.clone(), &version), event, "{version}");
	}
}

// As the event's origin signed it, which is how it is stored.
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
fn pdu_reads_both_reference_forms() {
	for event in [legacy_event(), bare_event()] {
		let pdu = Pdu::from_object(event).expect("valid PDU");

		assert_eq!(pdu.prev_events.as_slice(), [owned_event_id!("$p:origin.test")]);
		assert_eq!(pdu.auth_events.len(), 2);
	}

	let mut broken = legacy_event();
	let empty: CanonicalJsonValue = Vec::new().into();

	broken.insert("prev_events".into(), vec![empty].into());
	Pdu::from_object(broken).expect_err("a pair without an event ID");
}

// The legacy event as earlier releases stored it, without its previous event's hash.
fn bare_event() -> CanonicalJsonObject {
	let mut bare = legacy_event();

	bare.insert("prev_events".into(), vec!["$p:origin.test".into()].into());
	bare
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

// A create event as Synapse stored it, and the hash in its next event's reference.
#[test]
fn a_legacy_reference_has_the_hash_synapse_gives_it() {
	let create = object(json!({
		"signatures": {"fixture.test": {"ed25519:a_fix": concat!(
			"dm0KZu4apTC0Po5PR6/llvdputWRVLCOCN/X4ku2js3SuclLeChZFu8FN7GAI3gEWuvOFqN5TAGi",
			"F+8SoUJ+CA",
		)}},
		"auth_events": [], "prev_events": [], "room_id": "!oJQVyTSGLiQglUOMyi:fixture.test",
		"event_id": "$179406640849BLfzI:fixture.test", "type": "m.room.create", "depth": 1,
		"content": {"creator": "@fern:fixture.test", "room_version": "1"}, "state_key": "",
		"hashes": {"sha256": "xI+1f5EJHZFcLShu342wKFIVejNAkPo9DDkUqhpgi5E"},
		"origin_server_ts": 1_794_066_408_806_u64, "sender": "@fern:fixture.test",
	}));

	let event_id = event_id!("$179406640849BLfzI:fixture.test");
	let reference = legacy_reference(event_id, Some(create), &RoomVersionId::V1).expect("hashed");
	let expected = json!([event_id, { "sha256": "WnbLRryuupGqDiqSV+D1BAkMm+5AzgowhsUThV3cWuQ" }]);

	assert_eq!(reference, CanonicalJsonValue::try_from(expected).expect("canonical JSON"));
}

#[test]
fn a_received_legacy_event_is_sent_on_unchanged() {
	assert_eq!(into_outgoing_federation(received(), &RoomVersionId::V1), legacy_event());
}

fn received() -> CanonicalJsonObject {
	let rules = RoomVersionId::V1.rules().expect("known version");

	from_incoming_federation(
		room_id!("!r:origin.test"),
		event_id!("$e:origin.test"),
		legacy_event(),
		&rules,
	)
}

#[test]
fn a_received_legacy_event_with_a_bare_id_is_refused() {
	let rules = RoomVersionId::V1.rules().expect("known version");
	let room_id = room_id!("!r:origin.test");
	let event_id = event_id!("$e:origin.test");
	let receive = |event| Pdu::from_object_federation(room_id, event_id, event, &rules);

	receive(legacy_event()).expect("references as they are sent");
	receive(bare_event()).expect_err("a bare ID, which is not sent on as it came");
}

#[test]
fn a_reference_to_a_received_event_has_its_real_hash() {
	assert_eq!(reference_to(received()), reference_to(legacy_event()));
}

fn reference_to(event: CanonicalJsonObject) -> CanonicalJsonValue {
	legacy_reference(event_id!("$e:origin.test"), Some(event), &RoomVersionId::V1)
		.expect("hashed")
}

#[test]
fn a_reference_to_an_event_with_bare_ids_has_the_hash_it_is_sent_with() {
	let sent = into_outgoing_federation(bare_event(), &RoomVersionId::V1);

	assert_eq!(reference_to(bare_event()), reference_to(sent));
}
