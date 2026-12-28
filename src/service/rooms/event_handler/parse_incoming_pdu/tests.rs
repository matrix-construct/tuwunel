use ruma::{RoomId, RoomVersionId, room_id};
use serde_json::{Value as JsonValue, json, value::to_raw_value};

use super::parse_requested_pdu;

/// An event sent for a room is taken only when it names that room.
///
/// From version 12 on, a create event names none and is taken for the room
/// asked about.
#[test]
fn a_requested_event_names_its_room() {
	let room = room_id!("!asked:example.org");
	let create = json!({ "type": "m.room.create", "content": {} });
	let message = json!({ "type": "m.room.message", "content": {} });
	let (v11, v12) = (&RoomVersionId::V11, &RoomVersionId::V12);

	assert!(taken(v12, &create), "version 12 leaves the room out");
	assert!(!taken(v11, &create), "version 11 does not");

	for version in [v11, v12] {
		assert!(!taken(version, &message), "{version}: only a create event may leave it out");

		for event in [&create, &message] {
			assert!(taken(version, &named(event, json!(room))), "{version}: {event}");
			assert!(!taken(version, &named(event, json!("!other:example.org"))), "{event}");
			assert!(!taken(version, &named(event, json!(null))), "{version}: {event}");
		}
	}
}

fn taken(version: &RoomVersionId, event: &JsonValue) -> bool {
	let room: &RoomId = room_id!("!asked:example.org");
	let event = to_raw_value(event).expect("a test event serializes");

	parse_requested_pdu(room, version, &event).is_ok()
}

fn named(event: &JsonValue, room: JsonValue) -> JsonValue {
	let mut event = event.clone();

	event["room_id"] = room;
	event
}
