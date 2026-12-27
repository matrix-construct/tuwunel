use ruma::{
	events::{
		AnyMessageLikeEvent, AnyStateEvent, AnySyncMessageLikeEvent, AnySyncStateEvent,
		AnySyncTimelineEvent, AnyTimelineEvent, StateEvent, room::member::RoomMemberEventContent,
	},
	serde::Raw,
};
use serde_json::{json, value::RawValue as RawJsonValue};

use super::{formatted_unsigned, message_pdu, message_pdu_with};
use crate::{
	Event,
	event::{STICKY_KEY, STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY, STICKY_UNSTABLE_KEY, Sticky},
	pdu::Pdu,
};

const START: u64 = 1_838_188_000;

#[test]
fn sticky_formats_carry_the_key_and_remaining_time() {
	let released = sticky_pdu(600_000);
	let unstable = Pdu {
		sticky: None,
		sticky_unstable: released.sticky,
		..message_pdu()
	};

	for (carried, pdu) in [("released", released), ("unstable", unstable)] {
		let formats = every_format(&pdu, START + 100_000);

		for (format, event) in formats {
			let label = format!("{format}, from the {carried} name");
			let unsigned = &event["unsigned"];

			assert_eq!(event["sticky"], json!({ "duration_ms": 600_000 }), "{label}");
			assert_eq!(event["msc4354_sticky"], json!({ "duration_ms": 600_000 }), "{label}");
			assert_eq!(unsigned["sticky_duration_remaining_ms"], 500_000, "{label}");
			assert_eq!(unsigned["msc4354_sticky_duration_ttl_ms"], 500_000, "{label}");
			assert_eq!(unsigned["age"], 4, "{label}: the rest of unsigned");
		}
	}
}

fn sticky_pdu(duration_ms: u64) -> Pdu {
	Pdu {
		sticky: Some(Sticky { duration_ms }),
		..message_pdu()
	}
}

fn every_format(pdu: &Pdu, now: u64) -> [(&'static str, serde_json::Value); 7] {
	let sync_timeline: Raw<AnySyncTimelineEvent> = pdu.to_format_at(now);
	let timeline: Raw<AnyTimelineEvent> = pdu.to_format_at(now);
	let message: Raw<AnyMessageLikeEvent> = pdu.to_format_at(now);
	let sync_message: Raw<AnySyncMessageLikeEvent> = pdu.to_format_at(now);
	let state: Raw<AnyStateEvent> = pdu.to_format_at(now);
	let sync_state: Raw<AnySyncStateEvent> = pdu.to_format_at(now);
	let member: Raw<StateEvent<RoomMemberEventContent>> = pdu.to_format_at(now);

	[
		("sync timeline", formatted(sync_timeline.json())),
		("timeline", formatted(timeline.json())),
		("message", formatted(message.json())),
		("sync message", formatted(sync_message.json())),
		("state", formatted(state.json())),
		("sync state", formatted(sync_state.json())),
		("member", formatted(member.json())),
	]
}

fn formatted(event: &RawJsonValue) -> serde_json::Value {
	serde_json::from_str(event.get()).expect("formatted event should be valid JSON")
}

// A typed event is serialized again to be signed or redacted, so each name has to
// survive with its own value.
#[test]
fn typed_event_keeps_each_sticky_name_as_received() {
	let pdu = Pdu {
		sticky_unstable: Some(Sticky { duration_ms: 300_000 }),
		..sticky_pdu(600_000)
	};

	let event = serde_json::to_value(pdu.to_canonical_object()).expect("serializable event");

	assert_eq!(event["sticky"], json!({ "duration_ms": 600_000 }));
	assert_eq!(event["msc4354_sticky"], json!({ "duration_ms": 300_000 }));
}

#[test]
fn expired_sticky_format_keeps_the_key_without_a_remaining_time() {
	let sync: Raw<AnySyncTimelineEvent> = sticky_pdu(600_000).to_format_at(START + 600_000);

	let event = formatted(sync.json());

	assert_both_names(&event, 600_000);
	assert!(lacks_ttl(&event["unsigned"]), "expired copy kept a TTL");
}

fn assert_both_names(event: &serde_json::Value, duration_ms: u64) {
	let sticky = json!({ "duration_ms": duration_ms });

	assert_eq!(event[STICKY_KEY], sticky, "released name of {event}");
	assert_eq!(event[STICKY_UNSTABLE_KEY], sticky, "unstable name of {event}");
}

fn lacks_ttl(unsigned: &serde_json::Value) -> bool {
	[STICKY_TTL_KEY, STICKY_TTL_UNSTABLE_KEY]
		.into_iter()
		.all(|key| unsigned.get(key).is_none())
}

#[test]
fn plain_format_has_neither_the_key_nor_a_remaining_time() {
	let sync: Raw<AnySyncTimelineEvent> = message_pdu().to_format_at(START);
	let event = formatted(sync.json());

	assert!(event.get(STICKY_KEY).is_none(), "plain event gained the sticky key");
	assert!(event.get(STICKY_UNSTABLE_KEY).is_none(), "plain event gained the unstable key");
	assert!(lacks_ttl(&event["unsigned"]), "plain event gained a TTL");
}

#[test]
fn stored_copy_keeps_the_key_without_unsigned() {
	let stored = sticky_pdu(600_000).to_sync_message_like_without_unsigned();
	let event = formatted(stored.json());

	assert_both_names(&event, 600_000);
	assert!(event.get("unsigned").is_none(), "stored copy carried unsigned");
}

#[test]
fn nested_sticky_copy_gains_both_names_and_its_own_remaining_time() {
	let pdu = message_pdu_with(&json!({
		"redacted_because": {
			"type": "m.room.redaction",
			"content": {},
			"origin_server_ts": START,
			"sticky": { "duration_ms": 300_000 },
		},
		"m.relations": {
			"m.thread": {
				"count": 1,
				"latest_event": {
					"event_id": "$latest:example.com",
					"origin_server_ts": START,
					"msc4354_sticky": { "duration_ms": 600_000 },
				},
			},
		},
	}));

	let sync: Raw<AnySyncTimelineEvent> = pdu.to_format_at(START + 100_000);
	let unsigned = formatted_unsigned(sync.json());
	let latest = &unsigned["m.relations"]["m.thread"]["latest_event"];

	let redaction = &unsigned["redacted_because"];

	for (copy, duration, remaining) in [(latest, 600_000, 500_000), (redaction, 300_000, 200_000)]
	{
		let sticky = json!({ "duration_ms": duration });
		let unsigned = &copy["unsigned"];

		assert_eq!(copy["sticky"], sticky, "released name of {copy}");
		assert_eq!(copy["msc4354_sticky"], sticky, "unstable name of {copy}");
		assert_eq!(unsigned[STICKY_TTL_KEY], remaining, "remaining time of {copy}");
		assert_eq!(unsigned[STICKY_TTL_UNSTABLE_KEY], remaining, "and its old name");
	}

	assert!(lacks_ttl(&unsigned), "plain outer event gained a TTL");
}

#[test]
fn lapsed_copies_lose_a_remaining_time_formatted_earlier() {
	let pdu = message_pdu_with(&json!({
		STICKY_TTL_KEY: 1_000,
		STICKY_TTL_UNSTABLE_KEY: 1_000,
		"m.relations": {
			"m.thread": {
				"count": 1,
				"latest_event": {
					"event_id": "$latest:example.com",
					"origin_server_ts": START,
					"msc4354_sticky": { "duration_ms": 600_000 },
					"unsigned": { STICKY_TTL_KEY: 1_000, STICKY_TTL_UNSTABLE_KEY: 1_000 },
				},
			},
		},
	}));

	let sync: Raw<AnySyncTimelineEvent> = pdu.to_format_at(START + 700_000);
	let unsigned = formatted_unsigned(sync.json());
	let latest = &unsigned["m.relations"]["m.thread"]["latest_event"];

	assert!(lacks_ttl(&latest["unsigned"]), "lapsed nested copy kept a TTL");
	assert!(lacks_ttl(&unsigned), "plain outer event kept a TTL");
}
