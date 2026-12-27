//! The members `/messages` loads lazily come from the state the reader may see.
//!
//! A member event carries a profile, so one from after a departure would show
//! the former member something that came later.

use reqwest::Url;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{RoomId, UserId},
};

use super::{
	client::{Client, accepted},
	events,
	membership::room_path,
};

/// A sender's later profile stays hidden from a former member.
///
/// Both read the same message, and the sender, who is still in the room, gets
/// the new name with it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn members_at_the_departure(
	(owner, owner_id): (&Client<'_>, &UserId),
	(kicked, kicked_id): (&Client<'_>, &UserId),
) -> Result {
	let room_id = owner
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	owner.admit(&room_id, kicked, kicked_id).await?;
	owner.rename(&room_id, owner_id, "before").await?;
	owner.send_text(&room_id, "seen", "seen").await?;
	owner.act_on(&room_id, "kick", kicked_id).await?;
	owner.rename(&room_id, owner_id, "after").await?;

	let old = kicked.lazy_name(&room_id, owner_id).await?;
	let new = owner.lazy_name(&room_id, owner_id).await?;

	assert_eq!(old.as_deref(), Some("before"), "a former member reads a later profile");
	assert_eq!(new.as_deref(), Some("after"), "a member reads an old profile");

	Ok(())
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn rename(&self, room_id: &RoomId, user_id: &UserId, name: &str) -> Result {
	let content = json!({ "membership": "join", "displayname": name });

	self.put_state(room_id, "m.room.member", user_id.as_str(), &content)
		.await
		.map(drop)
}

#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn lazy_name(&self, room_id: &RoomId, user_id: &UserId) -> Result<Option<String>> {
	let filter = json!({ "lazy_load_members": true }).to_string();
	let url = self.url(&room_path(room_id, "messages"));
	let url = Url::parse_with_params(&url, [("dir", "b"), ("filter", &filter)])?;
	let reply = accepted(self.get_url(url.as_str()).await?).await?;
	let is_sender = |event: &&Value| event["state_key"] == user_id.as_str();
	let name = events(&reply["state"])
		.find(is_sender)
		.and_then(|event| event["content"]["displayname"].as_str())
		.map(Into::into);

	Ok(name)
}
