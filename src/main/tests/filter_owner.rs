//! A filter belongs to the user named in the path.
//!
//! A bridge may name one of its users there while the request itself is sent as
//! the bridge, so the sender does not tell whose filter it is.

#![cfg(test)]

mod appservice;

#[expect(dead_code, reason = "No room is created.")]
mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/get.rs"]
mod get;

#[path = "client/refused.rs"]
mod refused;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::UserId};

use self::{
	appservice::{Bridge, register_appservice},
	client::{Client, field, register},
	fixture::boot,
	refused::refused,
};

const ALICE_TOKEN: &str = "filter-owner-alice-access-token-000000";
const BOB_TOKEN: &str = "filter-owner-bob-access-token-00000000";
const CAROL_TOKEN: &str = "filter-owner-carol-access-token-000000";

const BRIDGE: Bridge<'static> = Bridge {
	id: "filter-owner",
	token: "filter-owner-bridge-access-token-00000",
	sender_localpart: "filter_bridge",
	users: Some("^@bridged_.*:localhost$"),
	aliases: None,
};

/// A user reads and creates only their own filters.
///
/// A bridge that names one of its users acts for that user.
#[test]
fn filter_owner() -> Result {
	boot("filter-owner", ["logging.enable=false"], async |services, base| {
		let alice = register(services, "alice", ALICE_TOKEN).await?;
		let bob = register(services, "bob", BOB_TOKEN).await?;
		let carol = register(services, "bridged_carol", CAROL_TOKEN).await?;

		register_appservice(services, &BRIDGE).await?;

		let client = |token| Client { services, base, token };
		let filter = json!({ "room": { "timeline": { "limit": 7 } } });

		let own = create(client(BOB_TOKEN), &bob, &filter).await?;
		let bridged = create(client(BRIDGE.token), &carol, &filter).await?;

		assert_eq!(client(BOB_TOKEN).get(&own).await?, filter);
		assert_eq!(client(CAROL_TOKEN).get(&bridged).await?, filter, "stored for another user");
		assert_eq!(client(BRIDGE.token).get(&bridged).await?, filter);

		for (token, owner, filter_path) in [
			(ALICE_TOKEN, &bob, &own),
			(BOB_TOKEN, &alice, &own),
			(BRIDGE.token, &bob, &own),
			(CAROL_TOKEN, &bob, &own),
		] {
			let client = client(token);
			let path = filter_path.replace(bob.as_str(), owner.as_str());
			let read = client.get_url(&client.url(&path)).await?;
			let written = client
				.post_url(&client.url(&filters(owner)), &filter)
				.await?;

			refused(read, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
			refused(written, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
		}

		Ok(())
	})
}

/// Stores a filter for its owner and returns the path to read it at.
///
/// A bridge may send the request on the owner's behalf.
#[tracing::instrument(level = "debug", skip_all)]
async fn create(client: Client<'_>, owner: &UserId, filter: &Value) -> Result<String> {
	let created = client.post(&filters(owner), filter).await?;

	Ok(format!("{}/{}", filters(owner), field(&created, "filter_id")?))
}

fn filters(owner: &UserId) -> String { format!("user/{owner}/filter") }
