#![cfg(test)]

use std::time::Duration;

use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	ruma::{RoomId, UserId},
	utils::BoolExt,
};
use tuwunel_service::Services;

use self::{
	client::{Client, poll_until, register},
	fixture::boot,
};

mod client;
mod fixture;

#[path = "client/get.rs"]
mod get;

#[path = "client/put.rs"]
mod put;

const INVITE_DEADLINE: Duration = Duration::from_secs(10);

const INVITER_TOKEN: &str = "invite-ignored-user-inviter-token";
const INVITEE_TOKEN: &str = "invite-ignored-user-invitee-token";

/// Drives an invite from a sender the recipient ignores.
///
/// The ignore list decides what sync serves, never what the server stores, so
/// the row has to be written and withheld rather than dropped. Dropping it
/// leaves room state and every federating server naming an invite the
/// recipient can neither see nor recover.
#[test]
fn an_ignored_invite_is_stored_and_surfaces_on_un_ignore() -> Result {
	boot("invite-ignored", [], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let inviter_id = register(services, "ignoredinviter", INVITER_TOKEN).await?;
	let invitee_id = register(services, "ignoredinvitee", INVITEE_TOKEN).await?;

	let inviter = Client { services, base, token: INVITER_TOKEN };
	let invitee = Client { services, base, token: INVITEE_TOKEN };

	invitee
		.set_ignored(&invitee_id, Some(&inviter_id))
		.await?;

	let body = json!({ "preset": "private_chat", "invite": [&invitee_id] });
	let room = inviter.create_room(&body).await?;

	invited(services, &invitee_id, &room)
		.await
		.ok_or_else(|| err!("the invite was dropped instead of stored"))?;

	invitee
		.sync_names_invite(&room)
		.await?
		.is_false()
		.ok_or_else(|| err!("sync served an invite from an ignored sender"))?;

	invitee.set_ignored(&invitee_id, None).await?;

	invitee
		.sync_names_invite(&room)
		.await?
		.ok_or_else(|| err!("the pending invite did not surface after un-ignoring"))?;

	inviter
		.set_ignored(&inviter_id, Some(&invitee_id))
		.await?;

	invites_whom_it_ignores(&inviter, &invitee_id).await
}

/// The inviter's own ignore list hides events and withholds no invite.
///
/// Both room creation and an explicit invite reach the invitee. The trusted
/// preset also grants them power level 100.
#[tracing::instrument(level = "debug", skip_all)]
async fn invites_whom_it_ignores(inviter: &Client<'_>, invitee_id: &UserId) -> Result {
	let body = json!({
		"preset": "trusted_private_chat",
		"room_version": "11",
		"invite": [invitee_id],
	});

	let created = inviter.create_room(&body).await?;
	let asked = inviter
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	inviter
		.post(&format!("rooms/{asked}/invite"), &json!({ "user_id": invitee_id }))
		.await?;

	for room in [&created, &asked] {
		invited(inviter.services, invitee_id, room)
			.await
			.ok_or_else(|| err!("the invite to {room} was dropped"))?;
	}

	let levels = inviter
		.get(&format!("rooms/{created}/state/m.room.power_levels/"))
		.await?;

	assert_eq!(levels["users"][invitee_id.as_str()], 100, "{levels}");

	Ok(())
}

/// Point the user's `m.ignored_user_list` at `ignored`, or empty it.
///
/// The list is written over the client API rather than the service so the test
/// exercises the same account-data path a client takes.
#[implement(Client, params = "<'_>")]
async fn set_ignored(&self, user_id: &UserId, ignored: Option<&UserId>) -> Result {
	let path = format!("user/{user_id}/account_data/m.ignored_user_list");
	let ignored_users = ignored.map_or_else(|| json!({}), |user| json!({ user.as_str(): {} }));

	self.put(&path, &json!({ "ignored_users": ignored_users }))
		.await
		.map(drop)
}

/// Whether an initial sync names the room among the invited rooms.
///
/// The sync is unfiltered and takes no timeout, so the answer is the whole
/// current invite set rather than a delta the test would have to sequence.
#[implement(Client, params = "<'_>")]
async fn sync_names_invite(&self, room_id: &RoomId) -> Result<bool> {
	let response = self.get("sync?timeout=0").await?;

	let named = response
		.pointer("/rooms/invite")
		.and_then(Value::as_object)
		.is_some_and(|invited| invited.contains_key(room_id.as_str()));

	Ok(named)
}

/// Whether the invite row lands before the deadline.
///
/// The membership write trails the createRoom response that triggers it, so
/// the row is polled rather than sampled once.
async fn invited(services: &Services, user_id: &UserId, room_id: &RoomId) -> bool {
	poll_until(INVITE_DEADLINE, async || {
		services
			.state_cache
			.is_invited(user_id, room_id)
			.await
	})
	.await
}
