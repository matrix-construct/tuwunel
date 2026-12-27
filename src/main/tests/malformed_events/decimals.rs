use reqwest::{Method, StatusCode};
use serde_json::json;
use tuwunel_core::Result;
use tuwunel_service::Services;

use super::{ALICE, BOB, latest::latest, refused::refused, signed_in};

/// Every route that takes state answers a decimal with `M_BAD_JSON`.
///
/// The check comes before those of the event's type and the authorization
/// rules, which would answer with codes of their own.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn decimals(services: &Services, base: &str) -> Result {
	let (user, alice) = signed_in(services, base, ALICE).await?;
	let (_, bob) = signed_in(services, base, BOB).await?;
	let room = bob
		.create_room(&json!({
			"preset": "trusted_private_chat",
			"invite": [user],
			"room_version": "11",
		}))
		.await?;

	alice
		.post(&format!("rooms/{room}/join"), &json!({}))
		.await?;

	let name = json!({ "name": "named by alice" });

	alice
		.put_state(&room, "m.room.name", "", &name)
		.await?;

	let before = latest(services, &room).await?;
	let cases = [
		(
			"m.room.member",
			user.as_str(),
			json!({ "membership": "join", "org.example.at": 1.5 }),
		),
		("m.room.canonical_alias", "", json!({ "alias": 1.5 })),
		(
			"m.room.power_levels",
			"",
			json!({ "users": { user.as_str(): 100 }, "ban": 50.5 }),
		),
		("m.room.name", "", json!({ "name": "again", "org.example.at": 1.5 })),
		("m.room.topic", "", json!({ "topic": "new", "org.example.at": 1.5 })),
	];

	for (event_type, state_key, content) in cases {
		let response = alice
			.put_state_response(&room, event_type, state_key, &content)
			.await?;

		refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

		let path = format!("rooms/{room}/state/{event_type}/{state_key}");
		let delayed = format!("{path}?org.matrix.msc4140.delay=60000");
		let response = alice
			.request(Method::PUT, &alice.url(&delayed), &content)
			.await?;

		refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;
	}

	assert_eq!(latest(services, &room).await?, before, "a refused event was stored");

	let join = alice.url(&format!("join/{room}"));
	let response = alice
		.post_url(&join, &json!({ "org.example.at": 1.5 }))
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

	let options = json!({ "power_level_content_override": { "ban": 50.5 } });
	let response = alice
		.post_url(&alice.url("createRoom"), &options)
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_BAD_JSON").await?;

	Ok(())
}
