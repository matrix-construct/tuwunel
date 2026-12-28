//! A room's server ACL decides who is let in, whatever its shape.
//!
//! A room without one lets every server in. An empty or malformed ACL
//! still applies whatever rules can be read.

use std::sync::Arc;

use ruma::{EventId, RoomId, events::StateEventType, room_id, server_name, user_id};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment};

use crate::{
	Services,
	test_utils::{fixture, pdu_json, set_room_state, store_outlier, with_state_key},
};

/// An ACL that allows nobody shuts every server out, and one with a malformed
/// field is enforced as far as it can be read.
///
/// `good.example` and `evil.example` ask in turn. Every room's ACL but the first
/// two would let both in if its shape turned it off.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn an_acl_decides_whatever_its_shape() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (good, evil) = (server_name!("good.example"), server_name!("evil.example"));
	let literal = server_name!("192.0.2.1");
	let control = json!({ "allow": ["*"], "deny": ["evil.example"] });
	let flag = |value: JsonValue| {
		json!({
			"allow": ["*"], "deny": ["evil.example"], "allow_ip_literals": value,
		})
	};

	let numbers = json!({ "allow": ["*", 7], "deny": [7, "evil.example"] });
	let text_deny = json!({ "allow": ["good.example"], "deny": "x" });
	let no_literals = json!({ "allow": ["*"], "deny": "x", "allow_ip_literals": false });
	let cases = [
		("control", control, [true, false, true]),
		("no-literals", flag(json!(false)), [true, false, false]),
		("empty", json!({}), [false, false, false]),
		("empty-allow", json!({ "allow": [] }), [false, false, false]),
		("both-wild", json!({ "allow": ["*"], "deny": ["*"] }), [false, false, false]),
		("text-flag", flag(json!("no")), [true, false, true]),
		("null-flag", flag(JsonValue::Null), [true, false, true]),
		("number-entries", numbers, [true, false, true]),
		("text-allow", json!({ "allow": "*" }), [false, false, false]),
		("text-deny", text_deny, [true, false, false]),
		("text-deny-no-literals", no_literals, [true, true, false]),
		("list-content", json!([true, ["*"], []]), [false, false, false]),
	];

	let open = room_id!("!open:localhost");

	let allowed = services
		.event_handler
		.acl_check(evil, open)
		.await
		.is_ok();

	assert!(allowed, "a room without an ACL lets all in");

	for (name, content, expected) in cases {
		let room = RoomId::parse(format!("!{name}:localhost"))?;
		let acl = EventId::parse(format!("${name}:localhost"))?;

		set_acl(services, &room, &acl, &content).await?;

		for (server, expected) in [good, evil, literal].into_iter().zip(expected) {
			let allowed = services
				.event_handler
				.acl_check(server, &room)
				.await
				.is_ok();

			assert_eq!(allowed, expected, "{server} under {content}");
		}
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn set_acl(
	services: &Services,
	room: &RoomId,
	event_id: &EventId,
	content: &JsonValue,
) -> Result {
	let kind = StateEventType::RoomServerAcl;
	let event = pdu_json(event_id, room, user_id!("@owner:localhost"), &kind, content);
	let event = with_state_key(event, "");
	let entry = store_outlier(services, &kind, "", event_id, event).await?;
	let state = services
		.state
		.set_event_state(event_id, room, Arc::new([entry].into()))
		.await?;

	set_room_state(services, room, state).await;

	Ok(())
}
