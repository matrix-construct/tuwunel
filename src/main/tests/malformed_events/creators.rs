use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::ID_MAX_BYTES};
use tuwunel_service::Services;

use super::{ALICE, refused::refused, signed_in};

/// A room of version 11 ignores an `additional_creators` that is no list of
/// user IDs.
///
/// Version 12 grants power by the list, so its authorization rules refuse a
/// malformed one, and a user ID longer than 255 bytes.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn creators(services: &Services, base: &str) -> Result {
	let (_, alice) = signed_in(services, base, ALICE).await?;
	let room = |version: &str, creators| {
		json!({
			"room_version": version,
			"creation_content": { "type": "m.space", "additional_creators": creators },
		})
	};

	for creators in [json!("@bob:localhost"), json!([5]), json!(["bob"]), json!(null)] {
		let ignored = alice
			.create_room(&room("11", creators.clone()))
			.await?;

		alice
			.send_text(&ignored, "used", "a room in use")
			.await?;

		let summary = alice
			.get_url(&alice.client_url("v1/", &format!("room_summary/{ignored}")))
			.await?
			.error_for_status()?
			.json::<Value>()
			.await?;

		assert_eq!(summary["room_type"], "m.space", "{creators}: {summary}");

		let response = alice
			.post_url(&alice.url("createRoom"), &room("12", creators))
			.await?;

		refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	}

	let trusted = json!({
		"room_version": "12",
		"preset": "trusted_private_chat",
		"invite": ["@bob:localhost"],
		"creation_content": { "additional_creators": ["bob"] },
	});

	let response = alice
		.post_url(&alice.url("createRoom"), &trusted)
		.await?;

	refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

	let oversized = format!("@{}:localhost", "x".repeat(ID_MAX_BYTES));
	let invited = json!({
		"room_version": "12",
		"preset": "trusted_private_chat",
		"invite": [oversized],
	});

	for body in [room("12", json!([oversized])), invited] {
		let response = alice
			.post_url(&alice.url("createRoom"), &body)
			.await?;

		refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	}

	for version in ["11", "12"] {
		let named = json!({
			"room_version": version,
			"creation_content": { "creator": "@bob:localhost" },
		});

		let named = alice.create_room(&named).await?;
		let create = alice
			.get(&format!("rooms/{named}/state/m.room.create/"))
			.await?;

		assert_eq!(create.get("creator"), None, "version {version}: {create}");
	}

	let listed = json!(["@bob:localhost"]);

	alice.create_room(&room("12", listed)).await?;

	Ok(())
}
