#![cfg(test)]

use reqwest::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::Result;

use self::{
	client::{Client, accepted, register},
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[expect(dead_code, reason = "Only the raw GET is used.")]
#[path = "client/get.rs"]
mod get;

#[path = "client/refused.rs"]
mod refused;

const ALICE_TOKEN: &str = "mutual-rooms-alice-token-0000000000";
const BOB_TOKEN: &str = "mutual-rooms-bob-token-000000000000";
const CAROL_TOKEN: &str = "mutual-rooms-carol-token-0000000000";

#[test]
fn stable_and_unstable_mutual_rooms() -> Result {
	fixture::boot("mutual-rooms", [], async |services, base| {
		register(services, "alice", ALICE_TOKEN).await?;
		let bob = register(services, "bob", BOB_TOKEN).await?;
		let carol = register(services, "carol", CAROL_TOKEN).await?;
		let alice = Client { services, base, token: ALICE_TOKEN };
		let other = Client { services, base, token: BOB_TOKEN };
		let room = alice
			.create_room(&json!({"preset": "public_chat"}))
			.await?;

		other
			.post(&format!("join/{room}"), &json!({}))
			.await?;

		for (prefix, counted) in [("v1/", true), ("unstable/uk.half-shot.msc2666/user/", false)] {
			let url = alice.client_url(prefix, &format!("mutual_rooms?user_id={bob}"));
			let http = &services.client.clients.default;

			assert_eq!(http.get(&url).send().await?.status(), StatusCode::UNAUTHORIZED);
			let body = get_json(&alice, &url).await?;

			assert_eq!(body["joined"], json!([room]));
			assert_eq!(body.get("count"), counted.then_some(&json!(1)));
			let empty_from = get_json(&alice, &format!("{url}&from=")).await?;

			assert_eq!(body, empty_from);

			let repeated = format!("?user_id={bob}&user_id={carol}");

			for query in ["", "?user_id=nobody", &repeated] {
				let url = alice.client_url(prefix, &format!("mutual_rooms{query}"));
				let reply = alice.get_url(&url).await?;

				refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
			}
		}

		let url = alice.client_url("v1/", &format!("mutual_rooms?user_id={carol}"));
		let empty = get_json(&alice, &url).await?;

		assert_eq!(empty["count"], 0);
		Ok(())
	})
}

async fn get_json(client: &Client<'_>, url: &str) -> Result<Value> {
	accepted(client.get_url(url).await?).await
}
