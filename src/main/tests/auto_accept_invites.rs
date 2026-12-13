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

const ACCEPT_DEADLINE: Duration = Duration::from_secs(10);

const INVITER_TOKEN: &str = "auto-accept-invites-inviter-token";
const INVITEE_TOKEN: &str = "auto-accept-invites-invitee-token";

/// Whether a created room's invitation is flagged a direct chat.
///
/// The flag reaches the invite's membership content only through room
/// creation, since the invite endpoint has no field carrying it.
#[derive(Clone, Copy)]
enum Chat {
	Direct,
	Plain,
}

/// Drives `auto_accept_invites` end to end over the client API.
///
/// The server is configured to accept direct invites only, so one invitation
/// must be joined on the invitee's behalf and recorded in their `m.direct`,
/// while an otherwise identical invitation to a plain room must be left for
/// them to answer.
#[test]
fn direct_invites_are_accepted_and_others_are_not() -> Result {
	boot(
		"auto-accept",
		["rooms.invites.auto_accept=true", "rooms.invites.auto_accept_direct_only=true"],
		exercise,
	)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let inviter_id = register(services, "autoacceptinviter", INVITER_TOKEN).await?;
	let invitee_id = register(services, "autoacceptinvitee", INVITEE_TOKEN).await?;

	let inviter = Client { services, base, token: INVITER_TOKEN };
	let invitee = Client { services, base, token: INVITEE_TOKEN };

	let plain = inviter
		.create_room(&invite_body(&invitee_id, Chat::Plain))
		.await?;

	let direct = inviter
		.create_room(&invite_body(&invitee_id, Chat::Direct))
		.await?;

	joined(services, &invitee_id, &direct)
		.await
		.ok_or_else(|| err!("the direct invitation was never accepted"))?;

	marked_direct(services, &invitee_id, &direct)
		.await
		.into_option()
		.ok_or_else(|| err!("the server does not read the accepted room back as direct"))?;

	invitee
		.marks_direct(&invitee_id, &inviter_id, &direct)
		.await?
		.ok_or_else(|| err!("the accepted room is missing from the invitee's m.direct"))?;

	joined(services, &invitee_id, &plain)
		.await
		.is_false()
		.ok_or_else(|| err!("a plain room invitation was accepted under the direct-only policy"))
}

/// A `createRoom` body inviting `invitee` into a private room.
///
/// Both rooms the test creates differ only in the direct-chat flag, so the
/// rest of the body is written once.
fn invite_body(invitee: &UserId, chat: Chat) -> Value {
	json!({
		"preset": "private_chat",
		"invite": [invitee],
		"is_direct": matches!(chat, Chat::Direct),
	})
}

/// Whether the user's `m.direct` names the room under `counterparty`.
#[implement(Client, params = "<'_>")]
async fn marks_direct(
	&self,
	user_id: &UserId,
	counterparty: &UserId,
	room_id: &RoomId,
) -> Result<bool> {
	let path = format!("user/{user_id}/account_data/m.direct");

	let response = self.get(&path).await?;

	let named = response
		.get(counterparty.as_str())
		.and_then(Value::as_array)
		.is_some_and(|rooms| {
			rooms
				.iter()
				.filter_map(Value::as_str)
				.any(|room| room.eq(room_id.as_str()))
		});

	Ok(named)
}

/// Whether the user reaches joined membership before the deadline.
///
/// Acceptance trails the invite, so membership is polled rather than sampled
/// once.
async fn joined(services: &Services, user_id: &UserId, room_id: &RoomId) -> bool {
	poll_until(ACCEPT_DEADLINE, async || {
		services
			.state_cache
			.is_joined(user_id, room_id)
			.await
	})
	.await
}

/// Whether the server reads the room back as direct before the deadline.
///
/// The `m.direct` write trails the join, so it is polled like the membership.
#[tracing::instrument(level = "debug", skip_all)]
async fn marked_direct(services: &Services, user_id: &UserId, room_id: &RoomId) -> bool {
	poll_until(ACCEPT_DEADLINE, async || {
		services
			.account_data
			.direct_rooms(user_id)
			.await
			.contains(room_id)
	})
	.await
}
