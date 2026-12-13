#![cfg(test)]

use reqwest::{Method, StatusCode};
use serde_json::json;
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/refused.rs"]
mod refused;

const OWNER_TOKEN: &str = "state-member-banned-room-owner-token";
const USER_TOKEN: &str = "state-member-banned-room-user-token";

/// A join sent as a member state event is refused in a banned room.
///
/// `/join` refuses a room the server banned, so the same membership sent
/// through the state endpoint must not let a non-admin in either.
#[test]
fn join_refused() -> Result { boot("state-member-banned-room", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "bannedroomowner", OWNER_TOKEN).await?;

	let user_id = register(services, "bannedroomuser", USER_TOKEN).await?;
	let owner = Client { services, base, token: OWNER_TOKEN };
	let user = Client { services, base, token: USER_TOKEN };
	let room_id = owner
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	services.metadata.ban_room(&room_id);

	let path = format!("rooms/{room_id}/state/m.room.member/{user_id}");
	let content = json!({ "membership": "join" });
	let response = user
		.request(Method::PUT, &user.url(&path), &content)
		.await?;

	refused(response, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
	assert!(
		!services
			.state_cache
			.is_joined(&user_id, &room_id)
			.await
	);

	Ok(())
}
