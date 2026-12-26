#![cfg(test)]

use reqwest::StatusCode;
use serde_json::json;
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	guest::register_guest,
	membership::room_path,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/guest.rs"]
mod guest;

#[expect(dead_code)] // Only the path of a room's endpoint is used.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/refused.rs"]
mod refused;

const OWNER_TOKEN: &str = "membership-refusals-room-owner-access-token";
const OPTIONS: [&str; 3] = [
	"registration.enable=true",
	r#"registration.token="membership-refusals-registration-token""#,
	"registration.guests.enable=true",
];

/// Two membership requests are refused under a code of their own.
///
/// Unbanning a user who is not banned names the state it needs, and a guest is
/// told that the room takes no guests, each with a 403.
#[test]
fn a_membership_refusal_names_its_reason() -> Result {
	boot("membership-refusals", OPTIONS, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let owner_id = register(services, "refusals-owner", OWNER_TOKEN).await?;
	let owner = Client { services, base, token: OWNER_TOKEN };
	let room_id = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let (_, guest_token) = register_guest(services, base).await?;
	let guest = Client { services, base, token: &guest_token };
	let unban = owner.url(&room_path(&room_id, "unban"));
	let unbanned = owner
		.post_url(&unban, &json!({ "user_id": owner_id }))
		.await?;

	refused(unbanned, StatusCode::FORBIDDEN, "M_BAD_STATE").await?;

	let join = guest.url(&room_path(&room_id, "join"));
	let joined = guest.post_url(&join, &json!({})).await?;

	refused(joined, StatusCode::FORBIDDEN, "M_GUEST_ACCESS_FORBIDDEN").await?;

	Ok(())
}
