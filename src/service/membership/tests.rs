use ruma::{CanonicalJsonObject, events::room::member::MembershipState, room_id, user_id};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Error, Result, config::Figment};

use super::test_utils::{parsed_template, templates_with_unsigned};
use crate::test_utils::{fixture, invite_only, membership, with_field};

/// A ban counts in a room this server is in, and one it cannot tell it left.
///
/// A room this server did leave may have lifted the ban since.
#[tokio::test]
async fn a_ban_counts_unless_the_room_was_left() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!banned:localhost");
	let (creator, banned) = (user_id!("@creator:localhost"), user_id!("@banned:localhost"));
	let state_lock = services.state.mutex.lock(room).await;
	let append = |builder| {
		services
			.timeline
			.build_and_append_pdu(builder, creator, room, &state_lock)
	};

	let is_banned = || {
		services
			.membership
			.banned_from_resident_room(banned, room)
	};

	invite_only(services, room, creator, &state_lock).await?;
	assert!(!is_banned().await);

	append(membership(banned, MembershipState::Ban)).await?;
	assert!(is_banned().await);

	services.state_cache.residency.fail();
	assert!(is_banned().await, "a failed residency read lifts no ban");

	services.state_cache.residency.recover();
	append(membership(creator, MembershipState::Leave)).await?;
	assert!(!is_banned().await);

	Ok(())
}

/// A resident's template is taken only when it is the asked-for member event of
/// the user in the room.
///
/// Each refused object differs from an accepted one in a single field, which
/// names something else or is absent. A template that is not an object is
/// refused too.
#[test]
fn a_template_for_another_member_event_is_refused() -> Result {
	let cases = [
		(MembershipState::Join, "knock"),
		(MembershipState::Knock, "join"),
		(MembershipState::Leave, "join"),
	];

	for (membership, other) in &cases {
		judges_template(membership, other)?;
	}

	Ok(())
}

fn judges_template(membership: &MembershipState, other: &str) -> Result {
	let room_id = room_id!("!template:example.test");
	let user_id = user_id!("@joiner:localhost");
	let parse = |template: &JsonValue| parsed_template(template, room_id, user_id, membership);

	for template in templates_with_unsigned(room_id, user_id, membership.as_str()) {
		let kept: CanonicalJsonObject = from_value(without_field(template.clone(), "unsigned"))?;

		assert_eq!(parse(&template)?, kept);

		for refused in mismatched(&template, other) {
			let refusal = parse(&refused);

			assert!(
				matches!(refusal, Err(Error::BadServerResponse(_))),
				"{membership}: {refused}"
			);
		}
	}

	Ok(())
}

fn mismatched(template: &JsonValue, membership: &str) -> impl Iterator<Item = JsonValue> {
	let changed = [
		("room_id", json!("!other:example.test")),
		("sender", json!("@other:localhost")),
		("state_key", json!("@other:localhost")),
		("type", json!("m.room.message")),
		("content", json!({ "membership": membership })),
		("content", json!({})),
		("content", json!("membership")),
	]
	.into_iter()
	.map(move |(key, value)| with_field(template.clone(), key, value));

	let absent = ["room_id", "sender", "state_key", "type", "content"]
		.into_iter()
		.map(move |key| without_field(template.clone(), key));

	changed.chain(absent).chain([json!([])])
}

fn without_field(mut template: JsonValue, key: &str) -> JsonValue {
	template
		.as_object_mut()
		.expect("a template is an object")
		.remove(key);

	template
}
