#![cfg(test)]

use axum::{Json, Router, routing::get};
use futures::future::ready;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::{
	answered::answered,
	bridge::Bridge,
	client::{Client, register},
	declaring::declare,
	fixture::boot,
};

#[expect(
	dead_code,
	reason = "Only registration and requests are used from the client harness."
)]
mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "appservice/bridge.rs"]
mod bridge;

#[path = "appservice/declaring.rs"]
mod declaring;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

const TOKEN: &str = "bridged-networks-user-access-token";

/// The networks bridges declare can be told apart.
#[test]
fn bridged_networks() -> Result { boot("bridged-networks", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "browser", TOKEN).await?;

	let client = Client { services, base, token: TOKEN };

	networks_are_identified(&client).await
}

/// The server identifies each network by its bridge and its network ID.
///
/// Two bridges naming one network differ in it, even where one bridge's ID
/// holds the separator. Whatever a bridge sends in the field is replaced, and
/// an instance without a network has none. The rest of the metadata is served
/// as the bridges sent it, unless it nests too deep to be read or its instances
/// are no list, which counts as no answer.
#[tracing::instrument(level = "debug", skip_all)]
async fn networks_are_identified(client: &Client<'_>) -> Result {
	let first = json!({
		"x-protocol": 42,
		"instances": [
			{ "network_id": "libera", "desc": "Libera", "fields": {}, "x-instance": [1] },
			{ "network_id": "b|libera", "desc": "Bar", "fields": {}, "instance_id": "forged" },
			{ "desc": "Nameless", "fields": {}, "instance_id": "forged" },
		],
	});

	let second = json!({
		"instances": [{ "network_id": "libera", "desc": "Libera again", "fields": {} }],
	});

	let bare = json!({ "x-protocol": 42, "instances": [] });
	let nested = (0..200).fold(json!(null), |inner, _| json!([inner]));
	let deep = json!({ "x-nested": nested, "instances": [{ "instance_id": "forged" }] });
	let unlisted = json!({ "instances": { "instance_id": "forged" } });
	let metadata = |protocol: &str, document: &Value| {
		let document = document.clone();
		let path = format!("/_matrix/app/v1/thirdparty/protocol/{protocol}");

		Router::new().route(&path, get(move || ready(Json(document))))
	};

	let bridge = |id, sender_localpart| Bridge {
		id,
		token: id,
		sender_localpart,
		users: None,
		aliases: None,
	};

	let several = metadata("irc", &second)
		.merge(metadata("bare", &bare))
		.merge(metadata("deep", &deep))
		.merge(metadata("unlisted", &unlisted));

	let a = bridge("a", "a_bot");
	let b = bridge("a|b", "b_bot");
	let _a = declare(client.services, &a, &["irc"], metadata("irc", &first)).await?;
	let _b = declare(client.services, &b, &["irc", "bare", "deep", "unlisted"], several).await?;

	let irc = json!({
		"x-protocol": 42,
		"instances": [
			{
				"network_id": "libera",
				"desc": "Libera",
				"fields": {},
				"x-instance": [1],
				"instance_id": "a|libera",
			},
			{
				"network_id": "b|libera",
				"desc": "Bar",
				"fields": {},
				"instance_id": "a|b|libera",
			},
			{ "desc": "Nameless", "fields": {} },
			{
				"network_id": "libera",
				"desc": "Libera again",
				"fields": {},
				"instance_id": "a%7Cb|libera",
			},
		],
	});

	for (path, expected) in [
		("protocols", json!({ "irc": irc, "bare": bare })),
		("protocol/irc", irc.clone()),
		("protocol/bare", bare.clone()),
	] {
		let url = client.url(&format!("thirdparty/{path}"));
		let reply = client
			.request(Method::GET, &url, &json!({}))
			.await?;

		let served: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

		assert_eq!(served, expected, "{path}");
	}

	for protocol in ["deep", "unlisted"] {
		let url = client.url(&format!("thirdparty/protocol/{protocol}"));
		let reply = client
			.request(Method::GET, &url, &json!({}))
			.await?;

		answered(reply, StatusCode::NOT_FOUND).await?;
	}

	Ok(())
}
