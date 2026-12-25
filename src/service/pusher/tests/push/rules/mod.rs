//! Push evaluation uses current rules and the reader's display name in the room.
//!
//! Old rules stay stored as they are, and the name in the reader's profile
//! counts for nothing where the room has another.

use ruma::{
	RoomId, UserId,
	events::{
		GlobalAccountDataEventType::PushRules,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	push::{RuleKind, Ruleset},
	room_id,
};
use serde_json::{Value as JsonValue, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::PduBuilder;

use super::{mention, room_with, text};
use crate::{
	Services,
	test_utils::{
		Fixture, RETIRED_RULE, alice, bob, fixture, put_display_name_rule,
		put_retired_mention_rules, send,
	},
};

/// Rules that still hold a retired mention rule are judged without it.
///
/// Bob's name in a message's text no longer highlights it, while a mention
/// does. What is stored stays as it was, and an empty ruleset stays empty.
#[tokio::test]
async fn retired_mention_rules_judge_no_event() -> Result {
	let (room, bob) = (room_id!("!retired:localhost"), bob());
	let Some(fixture) = shared_room(room).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	// Without a name in the room, no text would match the rule at all.
	rename(services, room, bob, Some("Bob")).await?;
	put_retired_mention_rules(services, bob).await?;

	let stored = async || {
		services
			.account_data
			.get_raw(None, bob, "m.push_rules")
			.await
			.map(|raw| raw.to_vec())
	};

	let before = stored().await?;

	assert_eq!(highlights_after(services, room, text("hello Bob")).await?, 0);
	assert_eq!(highlights_after(services, room, mention(bob)).await?, 1);
	assert_eq!(stored().await?, before, "judging an event wrote the rules");

	let judged = services.pusher.ruleset(bob).await;

	assert!(
		judged
			.get(RuleKind::Override, RETIRED_RULE)
			.is_none()
	);

	let empty = json!({ "type": PushRules, "content": { "global": Ruleset::new() } });

	services
		.account_data
		.update(None, bob, "m.push_rules".into(), &empty)
		.await?;

	let judged = services.pusher.ruleset(bob).await;

	assert!(judged.iter().next().is_none(), "an empty ruleset gained rules: {judged:?}");

	Ok(())
}

/// A rule on the reader's display name goes by their name in that room.
///
/// Without one there, no text matches, their name elsewhere included.
#[tokio::test]
async fn a_display_name_rule_reads_the_name_in_the_room() -> Result {
	let (room, bob) = (room_id!("!named:localhost"), bob());
	let Some(fixture) = shared_room(room).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	services
		.profile
		.set_displayname(bob, Some("Global"), None)
		.await?;

	put_display_name_rule(services, bob).await?;
	rename(services, room, bob, Some("Robin")).await?;

	assert_eq!(highlights_after(services, room, text("hello Global")).await?, 0);
	assert_eq!(highlights_after(services, room, text("hello Robin")).await?, 1);

	// An event of Bob's own clears his counts.
	rename(services, room, bob, None).await?;

	for body in ["hello Robin", "hello Global", "hello bob", ""] {
		assert_eq!(highlights_after(services, room, text(body)).await?, 0, "{body:?}");
	}

	Ok(())
}

/// Boots the fixture and puts Alice and Bob in the room.
///
/// The parent process gets `None`, as from [`fixture`].
async fn shared_room(room: &RoomId) -> Result<Option<Fixture>> {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(None);
	};

	room_with(&fixture.services, room, alice(), &[bob()]).await?;

	Ok(Some(fixture))
}

async fn highlights_after(services: &Services, room: &RoomId, content: JsonValue) -> Result<u64> {
	let state_lock = services.state.mutex.lock(room).await;

	send(services, room, alice(), content, &state_lock).await?;

	let highlights = services.pusher.highlight_count(bob(), room).await;

	Ok(highlights)
}

async fn rename(
	services: &Services,
	room: &RoomId,
	user: &UserId,
	displayname: Option<&str>,
) -> Result {
	let content = RoomMemberEventContent {
		displayname: displayname.map(ToOwned::to_owned),
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	let builder = PduBuilder::state(user.as_str(), &content);
	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(builder, user, room, &state_lock)
		.await?;

	Ok(())
}
