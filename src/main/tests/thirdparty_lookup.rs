#![cfg(test)]

use std::{collections::BTreeMap, iter::from_fn};

use axum::{
	Json, Router,
	http::{StatusCode, Uri},
	routing::get,
};
use futures::future::ready;
use reqwest::Method;
use serde_json::{Value, json};
use serde_urlencoded::from_str;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tuwunel_core::{Result, itertools::Itertools};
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

/// A bridge's answer to each lookup it knows, keyed as [`lookup_of`] names it.
///
/// An empty array is an answer that finds nothing; a lookup without a key is
/// refused.
type Answers = BTreeMap<&'static str, Value>;

const TOKEN: &str = "thirdparty-lookup-user-access-token";

/// Third-party lookups join what the bridges find, and finding nothing is 404.
///
/// A lookup by protocol asks the bridges declaring it; a lookup by Matrix ID
/// asks those declaring any protocol whose namespace holds the ID. The fields
/// of a result keep numbers and nested values, since the text gives them no
/// type.
#[test]
fn thirdparty_lookup() -> Result { boot("thirdparty-lookup", [], exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "asker", TOKEN).await?;

	let fields = json!({ "channel_id": 42, "nested": { "topic": null }, "nick": "robin" });
	let user = json!({ "userid": "@irc_robin:localhost", "protocol": "irc", "fields": fields });
	let room = json!({ "alias": "#irc_a:localhost", "protocol": "irc", "fields": fields });
	let twin = json!({ "userid": "@irc_robin:localhost", "protocol": "gitter", "fields": {} });

	let first_answers = Answers::from([
		("user/irc nick=robin", json!([user])),
		("location/irc", json!([room])),
		("user userid=@irc_robin:localhost", json!([user])),
		("location alias=#irc_a:localhost", json!([room])),
	]);

	let second_answers = Answers::from([
		("user/irc nick=robin", json!([])),
		("location/irc", json!([])),
		("user/gitter", json!([])),
		("location/gitter", json!([])),
		("user userid=@irc_robin:localhost", json!([twin])),
		("user userid=@irc_nobody:localhost", json!([])),
	]);

	let (tx, mut asked) = unbounded_channel();
	let declared = async |id, sender_localpart, protocols: &[&str], answers| {
		let bridge = Bridge {
			id,
			token: id,
			sender_localpart,
			users: Some("@irc_.*"),
			aliases: Some("#irc_.*"),
		};

		declare(services, &bridge, protocols, stand_in(id, answers, tx.clone())).await
	};

	let _a = declared("a", "a_bot", &["irc"], first_answers.clone()).await?;
	let _b = declared("b", "b_bot", &["irc", "gitter", "slack"], second_answers).await?;
	let _c = declared("c", "c_bot", &[], first_answers).await?;

	let client = Client { services, base, token: TOKEN };

	for (lookup, found, expected_bridges) in [
		("user/irc?nick=robin", Some(json!([user])), "ab"),
		("location/irc", Some(json!([room])), "ab"),
		("user/gitter", None, "b"),
		("location/gitter", None, "b"),
		("user/slack", None, "b"),
		("location/slack", None, "b"),
		("user/xmpp", None, ""),
		("location/xmpp", None, ""),
		("user?userid=@irc_robin:localhost", Some(json!([user, twin])), "ab"),
		("location?alias=%23irc_a:localhost", Some(json!([room])), "ab"),
		("user?userid=@irc_nobody:localhost", None, "ab"),
		("location?alias=%23irc_nowhere:localhost", None, "ab"),
		("user?userid=@asker:localhost", None, ""),
		("location?alias=%23lounge:localhost", None, ""),
		("user?userid=@a_bot:localhost", None, "a"),
		("user?userid=@irc_robin:remote.example", None, ""),
	] {
		let url = client.url(&format!("thirdparty/{lookup}"));
		let reply = client
			.request(Method::GET, &url, &json!({}))
			.await?;

		let status = found
			.as_ref()
			.map_or(StatusCode::NOT_FOUND, |_| StatusCode::OK);

		let body: Value = serde_json::from_str(&answered(reply, status).await?)?;
		let bridges: String = from_fn(|| asked.try_recv().ok())
			.sorted()
			.collect();

		assert_eq!(bridges, expected_bridges, "bridges asked for {lookup}");

		match found {
			| Some(found) => assert_eq!(body, found, "{lookup}"),
			| None => assert_eq!(body["errcode"], "M_NOT_FOUND", "{lookup}"),
		}
	}

	Ok(())
}

/// A bridge that answers the lookups it knows and refuses any other.
///
/// Each `GET` hands the bridge's id on through `asked`.
fn stand_in(id: &'static str, answers: Answers, asked: UnboundedSender<&'static str>) -> Router {
	let answer = move |uri: Uri| {
		asked.send(id).ok();

		let found = answers.get(lookup_of(&uri).as_str()).cloned();

		ready(found.map(Json).ok_or(StatusCode::NOT_FOUND))
	};

	Router::new().fallback_service(get(answer))
}

/// Names a lookup by its path below `thirdparty/` and its query.
///
/// The credential the server adds to the query is left out.
fn lookup_of(uri: &Uri) -> String {
	let path = uri
		.path()
		.trim_start_matches("/_matrix/app/v1/thirdparty/");

	from_str::<Vec<(String, String)>>(uri.query().unwrap_or_default())
		.unwrap_or_default()
		.into_iter()
		.filter(|(name, _)| name.ne("access_token"))
		.fold(path.to_owned(), |lookup, (name, value)| format!("{lookup} {name}={value}"))
}
