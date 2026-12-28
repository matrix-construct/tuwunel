//! Who may list a room's members, and which of them a request asks for.
//!
//! A world-readable room shows anyone its member events and its joined members.
//! The filters of a request narrow the events alone.

#![cfg(test)]

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	itertools::Itertools,
	ruma::{CanonicalJsonObject, OwnedRoomId, RoomId, UserId, events::StateEventType},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	client::{Client, register},
	fixture::boot,
	membership::room_path,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/get.rs"]
mod get;

#[path = "client/membership.rs"]
#[expect(
	dead_code,
	reason = "Only the self-action and the room path are used."
)]
mod membership;

#[path = "client/refused.rs"]
mod refused;

const OWNER: &str = "member-lists-owner-client-access-token";
const OUTSIDER: &str = "member-lists-outsider-client-access-token";

#[test]
fn a_room_lists_its_members() -> Result { boot("member_lists", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "owner", OWNER).await?;

	register(services, "outsider", OUTSIDER).await?;

	let owner = Client { services, base, token: OWNER };
	let outsider = Client { services, base, token: OUTSIDER };

	joined_members_are_for_peekers(&owner, &outsider).await?;
	unreadable_names_hide_nobody(&owner, &owner_id).await?;
	filters_add_up(&owner, &outsider).await
}

/// The joined members are listed for whoever may peek into the room.
///
/// Anyone may while the room is world-readable. With shared history only a
/// joined user may, and leaving takes the list away again.
#[tracing::instrument(level = "debug", skip_all)]
async fn joined_members_are_for_peekers(owner: &Client<'_>, outsider: &Client<'_>) -> Result {
	let open = room_with_history(owner, "world_readable").await?;

	for list in ["joined_members", "members"] {
		let url = outsider.url(&room_path(&open, list));

		answered(outsider.get_url(&url).await?, StatusCode::OK).await?;
	}

	let shared = room_with_history(owner, "shared").await?;
	let joined = outsider.url(&room_path(&shared, "joined_members"));

	refused(outsider.get_url(&joined).await?, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
	outsider.act(&shared, "join").await?;
	answered(outsider.get_url(&joined).await?, StatusCode::OK).await?;
	outsider.act(&shared, "leave").await?;

	refused(outsider.get_url(&joined).await?, StatusCode::FORBIDDEN, "M_FORBIDDEN")
		.await
		.map(drop)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn room_with_history(owner: &Client<'_>, visibility: &str) -> Result<OwnedRoomId> {
	let visibility = json!({
		"type": "m.room.history_visibility",
		"state_key": "",
		"content": { "history_visibility": visibility },
	});

	owner
		.create_room(&json!({ "preset": "public_chat", "initial_state": [visibility] }))
		.await
}

/// A member with a non-string display name and avatar URL is still listed.
///
/// No client of this server can send such a member event, but another server
/// can, so the stored one is given that content.
#[tracing::instrument(level = "debug", skip_all)]
async fn unreadable_names_hide_nobody(owner: &Client<'_>, owner_id: &UserId) -> Result {
	let room = owner.create_room(&json!({})).await?;

	let content = json!({ "membership": "join", "displayname": 5, "avatar_url": [] });

	damage_member(owner.services, &room, owner_id, content).await?;

	let owner_id = owner_id.as_str();

	let joined = owner
		.get(&room_path(&room, "joined_members"))
		.await?;

	assert_eq!(joined["joined"], json!({ owner_id: {} }), "{joined}");

	let queries = ["", "?membership=join", "?not_membership=leave"];

	for query in queries {
		assert_eq!(owner.listed(&room, query).await?, [owner_id], "{query}");
	}

	let content = json!({ "membership": 5 });

	damage_member(owner.services, &room, owner_id.try_into()?, content).await?;

	// Without a readable membership only an unfiltered request can name them.
	for (query, listed) in queries.into_iter().zip([1, 0, 0]) {
		assert_eq!(owner.listed(&room, query).await?.len(), listed, "{query}");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn damage_member(
	services: &Services,
	room: &RoomId,
	user_id: &UserId,
	content: Value,
) -> Result {
	let event_id = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomMember, user_id.as_str())
		.await?;

	let pdu_id = services.timeline.get_pdu_id(&event_id).await?;
	let stored = services.timeline.get_pdu_json(&event_id).await?;
	let damaged: CanonicalJsonObject = stored
		.into_iter()
		.filter(|(key, _)| key != "content")
		.chain([("content".into(), content.try_into()?)])
		.collect();

	services
		.timeline
		.replace_pdu(&pdu_id, &damaged)
		.await
}

/// The users whose member events a room lists for a query.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn listed(&self, room: &RoomId, query: &str) -> Result<Vec<String>> {
	let page = self
		.get(&room_path(room, &format!("members{query}")))
		.await?;

	let listed = page["chunk"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|event| event["state_key"].as_str())
		.map(ToOwned::to_owned)
		.collect();

	Ok(listed)
}

/// Of the two membership filters, a member need match only one.
///
/// The owner is joined and the outsider has left.
#[tracing::instrument(level = "debug", skip_all)]
async fn filters_add_up(owner: &Client<'_>, outsider: &Client<'_>) -> Result {
	let room = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	outsider.act(&room, "join").await?;
	outsider.act(&room, "leave").await?;

	for (query, expected) in [
		("", "join leave"),
		("?membership=join", "join"),
		("?not_membership=join", "leave"),
		("?membership=join&not_membership=join", "join leave"),
		("?membership=join&not_membership=leave", "join"),
		("?membership=invite&not_membership=leave", "join"),
		("?membership=leave&not_membership=ban", "join leave"),
	] {
		let page = owner
			.get(&room_path(&room, &format!("members{query}")))
			.await?;

		let listed = page["chunk"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|event| event["content"]["membership"].as_str())
			.sorted_unstable()
			.join(" ");

		assert_eq!(listed, expected, "{query}");
	}

	Ok(())
}
