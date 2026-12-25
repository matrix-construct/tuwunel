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
	fixture::boot,
	plain_stub::{loopback, serve},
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

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

const TOKEN: &str = "thirdparty-lookup-user-access-token";

/// A bridge's lookup results reach the client whatever JSON their fields hold.
///
/// Both the user and the location lookup must keep numbers and nested values,
/// since the text gives the fields no type.
#[test]
fn thirdparty_lookup() -> Result { boot("thirdparty-lookup", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "asker", TOKEN).await?;

	let fields = json!({ "channel_id": 42, "nested": { "topic": null }, "nick": "robin" });
	let user = json!([{ "userid": "@irc_robin:localhost", "protocol": "irc", "fields": fields }]);
	let location = json!([{ "alias": "#irc_a:localhost", "protocol": "irc", "fields": fields }]);
	let (listener, origin) = loopback()?;
	let answer = |found: &Value| {
		let found = found.clone();

		get(move || ready(Json(found)))
	};

	let app = Router::new()
		.route("/_matrix/app/v1/thirdparty/user/irc", answer(&user))
		.route("/_matrix/app/v1/thirdparty/location/irc", answer(&location));

	let _bridge = serve(services, listener, app)?;
	let bridge = Bridge {
		id: "thirdparty-lookup",
		token: "thirdparty-lookup-as-token",
		sender_localpart: "irc_bot",
		users: None,
		aliases: None,
	};

	let exclusive = true;
	let mut registration = bridge.registration(exclusive); // no setter for either field

	registration.url = Some(origin);
	registration.protocols = Some(vec!["irc".to_owned()]);

	services
		.appservice
		.register_appservice(registration)
		.await?;

	let client = Client { services, base, token: TOKEN };

	for (kind, found) in [("user", user), ("location", location)] {
		let url = client.url(&format!("thirdparty/{kind}/irc"));
		let reply = client
			.request(Method::GET, &url, &json!({}))
			.await?;

		let listed: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

		assert_eq!(listed, found, "{kind}");
	}

	Ok(())
}
