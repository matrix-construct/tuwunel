#![cfg(test)]

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{RoomId, UserId},
};
use tuwunel_service::Services;

use self::{
	appservice::{Bridge, register_appservice},
	client::{Client, register},
	fixture::boot,
};

mod appservice;
mod client;
mod fixture;

struct Refusal<'a> {
	method: Method,
	kind: &'a str,
	body: Option<&'static str>,
	answer: (StatusCode, &'a str),
}

const OWNER_TOKEN: &str = "account-data-delete-owner-token-00";
const BRIDGE_TOKEN: &str = "account-data-delete-bridge-token-0";
const KIND: &str = "org.example.deletable";

// The types a client may neither set nor delete.
const MANAGED: [&str; 2] = ["m.fully_read", "m.push_rules"];

#[test]
fn deletion_respects_protected_types_and_ownership() -> Result {
	boot("account-data-delete", ["logging.enable=false"], exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let owner = register(services, "owner", OWNER_TOKEN).await?;
	let bridged =
		register(services, "bridged_alice", "account-data-bridged-alice-token-0").await?;

	let bridge = Bridge {
		id: "account-data",
		token: BRIDGE_TOKEN,
		sender_localpart: "bridge_bot",
		users: Some("^@bridged_.*$"),
		aliases: None,
	};

	register(services, "bridge_bot", "account-data-bridge-bot-user-token").await?;
	register_appservice(services, &bridge).await?;

	let ordinary = Client { services, base, token: OWNER_TOKEN };
	let appservice = Client { services, base, token: BRIDGE_TOKEN };

	let room = ordinary.create_room(&json!({})).await?;

	for room in [None, Some(room.as_ref())] {
		owned(&ordinary, &owner, room).await?;
		owned(&appservice, &bridged, room).await?;

		let forbidden = || Refusal {
			method: Method::DELETE,
			kind: KIND,
			body: None,
			answer: (StatusCode::FORBIDDEN, "M_FORBIDDEN"),
		};

		untouched(&ordinary, &bridged, room, forbidden()).await?;
		untouched(&appservice, &owner, room, forbidden()).await?;
	}

	Ok(())
}

async fn owned(client: &Client<'_>, user: &UserId, room: Option<&RoomId>) -> Result {
	let answer = (StatusCode::METHOD_NOT_ALLOWED, "M_BAD_JSON");

	for kind in MANAGED {
		for (method, body) in [(Method::DELETE, None), (Method::PUT, Some("{}"))] {
			untouched(client, user, room, Refusal { method, kind, body, answer }).await?;
		}
	}

	// Read as an empty object, a PUT without a body would delete the item too.
	for (body, errcode) in [
		(None, "M_NOT_JSON"),
		(Some("[1]"), "M_BAD_JSON"),
		(Some(r#""x""#), "M_BAD_JSON"),
		(Some("1"), "M_BAD_JSON"),
		(Some("true"), "M_BAD_JSON"),
		(Some("null"), "M_BAD_JSON"),
	] {
		let refusal = Refusal {
			method: Method::PUT,
			kind: KIND,
			body,
			answer: (StatusCode::BAD_REQUEST, errcode),
		};

		untouched(client, user, room, refusal).await?;
	}

	stored(client, user, room).await?;
	allowed(client, user, room).await
}

/// A refused request leaves the stored item and its position as they were.
///
/// The position is compared as well, since a write of the same content would
/// still send the item to every device again.
#[tracing::instrument(level = "debug", skip_all)]
async fn untouched(
	client: &Client<'_>,
	user: &UserId,
	room: Option<&RoomId>,
	Refusal {
		method,
		kind,
		body,
		answer: (status, code),
	}: Refusal<'_>,
) -> Result {
	seed(client.services, user, room, kind).await?;

	let data = &client.services.account_data;
	let before = data.get_raw(room, user, kind).await?.to_vec();
	let count = data.last_count(room, user, None).await?;
	let path = path(user, room, kind);
	let (actual, reply) = request(client, method, &path, body).await?;

	assert_eq!(actual, status, "{path} with {body:?}: {reply}");
	assert_eq!(reply["errcode"], code, "{path} with {body:?}");
	assert_eq!(data.get_raw(room, user, kind).await?.as_ref(), before, "{path}");
	assert_eq!(data.last_count(room, user, None).await?, count, "{path}");

	Ok(())
}

/// Any JSON object is stored.
///
/// A fraction is ordinary JSON that canonical JSON refuses, so it would show a
/// check borrowed from event content.
#[tracing::instrument(level = "debug", skip_all)]
async fn stored(client: &Client<'_>, user: &UserId, room: Option<&RoomId>) -> Result {
	let path = path(user, room, KIND);
	let (status, reply) = request(client, Method::PUT, &path, Some(r#"{"a":1.5}"#)).await?;

	assert_eq!((status, reply), (StatusCode::OK, json!({})), "{path}");

	let (status, reply) = request(client, Method::GET, &path, None).await?;

	assert_eq!((status, reply), (StatusCode::OK, json!({ "a": 1.5 })), "{path}");

	Ok(())
}

async fn allowed(client: &Client<'_>, user: &UserId, room: Option<&RoomId>) -> Result {
	seed(client.services, user, room, KIND).await?;

	let path = path(user, room, KIND);

	for _ in 0..2 {
		let (status, body) = request(client, Method::DELETE, &path, None).await?;

		assert_eq!(status, StatusCode::OK, "{path}: {body}");
		assert_eq!(body, json!({}), "{path}");

		let (status, body) = request(client, Method::GET, &path, None).await?;

		assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
		assert_eq!(body["errcode"], "M_NOT_FOUND", "{path}");
	}

	let stored = client
		.services
		.account_data
		.get_raw(room, user, KIND)
		.await?;

	let stored: Value = serde_json::from_slice(&stored)?;

	assert_eq!(stored["content"], json!({}));

	Ok(())
}

async fn seed(services: &Services, user: &UserId, room: Option<&RoomId>, kind: &str) -> Result {
	let event = json!({ "type": kind, "content": { "preserved": true } });

	services
		.account_data
		.update(room, user, kind.into(), &event)
		.await
}

fn path(user: &UserId, room: Option<&RoomId>, kind: &str) -> String {
	match room {
		| None => format!("user/{user}/account_data/{kind}"),
		| Some(room) => format!("user/{user}/rooms/{room}/account_data/{kind}"),
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn request(
	client: &Client<'_>,
	method: Method,
	path: &str,
	body: Option<&'static str>,
) -> Result<(StatusCode, Value)> {
	let version = if method == Method::DELETE {
		"unstable/org.matrix.msc3391"
	} else {
		"v3"
	};
	let url = format!("{}/_matrix/client/{version}/{path}", client.base);
	let response = client
		.services
		.client
		.clients
		.default
		.request(method, url)
		.bearer_auth(client.token)
		.body(body.unwrap_or_default())
		.send()
		.await?;

	let status = response.status();
	let body = response.json().await?;

	Ok((status, body))
}
