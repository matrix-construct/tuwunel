#![cfg(test)]

use serde_json::json;
use tuwunel_core::{
	Result,
	ruma::{
		UserId,
		events::{StateEventType, room::power_levels::RoomPowerLevelsEventContent},
	},
};
use tuwunel_matrix::{Event, PduEvent};
use tuwunel_service::Services;

use self::{
	admin::{accepted, refused},
	client::{Client, register},
	fixture::boot,
};

mod admin;
mod client;
mod fixture;

const CREATOR_TOKEN: &str = "admin-force-demote-creator-access-token";
const MODERATOR_TOKEN: &str = "admin-force-demote-moderator-access-token";
const MEMBER_TOKEN: &str = "admin-force-demote-member-access-token";

const NOTHING: &str = "has no power level of their own to give up";

/// `force-demote` takes away a power level the user holds, and says so when
/// there is none.
///
/// The creator of a version 12 room outranks everyone without an entry in the
/// power levels, so no event could demote them.
#[test]
fn force_demote_needs_an_entry_to_remove() -> Result { boot("admin-force-demote", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let creator = register(services, "creator", CREATOR_TOKEN).await?;
	let moderator = register(services, "moderator", MODERATOR_TOKEN).await?;
	let member = register(services, "member", MEMBER_TOKEN).await?;
	let client = |token| Client { services, base, token };

	let body = json!({
		"preset": "public_chat",
		"room_version": "12",
		"power_level_content_override": { "users": { moderator.as_str(): 100 } },
	});

	let room = client(CREATOR_TOKEN).create_room(&body).await?;

	for token in [MODERATOR_TOKEN, MEMBER_TOKEN] {
		client(token)
			.post(&format!("join/{room}"), &json!({}))
			.await?;
	}

	let demote = |user_id: &UserId| format!("users force-demote {user_id} {room}");

	let levels = async || {
		services
			.state_accessor
			.room_state_get(&room, &StateEventType::RoomPowerLevels, "")
			.await
	};

	let holds_level = |event: &PduEvent| {
		event
			.get_content()
			.map(|levels: RoomPowerLevelsEventContent| levels.users.contains_key(&moderator))
	};

	let before = levels().await?;

	assert!(holds_level(&before)?);

	refused(services, &demote(&creator), NOTHING).await?;
	refused(services, &demote(&member), NOTHING).await?;

	let refused_event = levels().await?;

	assert_eq!(refused_event.event_id(), before.event_id(), "a refusal sends no event");

	accepted(services, &demote(&moderator)).await?;

	let after = levels().await?;

	assert!(!holds_level(&after)?);

	refused(services, &demote(&moderator), NOTHING).await
}
