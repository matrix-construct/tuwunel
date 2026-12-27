#![cfg(test)]

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{
		RoomId, UserId,
		events::{
			RoomAccountDataEventType,
			tag::{TagName, Tags},
		},
	},
	utils::result::NotFound,
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::{Client, register},
	fixture::boot,
	refused::refused,
};

mod appservice;
mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/refused.rs"]
mod refused;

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

	tagged(&ordinary, &owner, &bridged, &room).await?;
	tagged(&appservice, &bridged, &owner, &room).await?;
	tag_keeps_its_fields(&ordinary, &owner, &room).await?;
	an_unreadable_tag_hides_no_other(&ordinary, &owner, &room).await?;
	bounds_tag_names(&ordinary, &owner, &room).await?;
	deletion_is_announced(&ordinary).await?;
	initial_sync_leaves_it_out(&ordinary, &owner).await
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

/// The caller tags a room for a user it may act as, and for no other.
///
/// A refused request leaves the tags of both users as they were.
#[tracing::instrument(level = "debug", skip_all)]
async fn tagged(client: &Client<'_>, own: &UserId, other: &UserId, room: &RoomId) -> Result {
	let services = client.services;
	let order = json!({ "order": 0.25 });
	let work = tag_url(client, own, room, "u.work");
	let tagged = client.request(Method::PUT, &work, &order).await?;

	answered(tagged, StatusCode::OK).await?;
	services
		.account_data
		.set_room_tag(other, room, "u.kept".into(), None)
		.await?;

	let mine = tags(services, own, room).await?;
	let before = tag_rows(services, [own, other], room).await?;

	assert!(mine.contains_key(&TagName::from("u.work")), "{own} has {mine:?}");

	for (method, tag) in [(Method::PUT, "u.kept"), (Method::DELETE, "u.kept"), (Method::GET, "")]
	{
		let url = tag_url(client, other, room, tag);
		let reply = client.request(method, &url, &order).await?;

		refused(reply, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;

		let after = tag_rows(services, [own, other], room).await?;

		assert_eq!(after, before, "a refused request for {other}'s tags changed one");
	}

	let read = client
		.request(Method::GET, &tag_url(client, own, room, ""), &json!({}))
		.await?;

	let read: Value = serde_json::from_str(&answered(read, StatusCode::OK).await?)?;

	assert_eq!(read["tags"]["u.work"], order, "{read}");

	let untagged = client
		.request(Method::DELETE, &work, &json!({}))
		.await?;

	answered(untagged, StatusCode::OK).await?;

	let mine = tags(services, own, room).await?;

	assert!(!mine.contains_key(&TagName::from("u.work")), "{own} still has {mine:?}");

	Ok(())
}

// The specification calls a tag's value extra data, of which the order is one example.
#[tracing::instrument(level = "debug", skip_all)]
async fn tag_keeps_its_fields(client: &Client<'_>, user: &UserId, room: &RoomId) -> Result {
	let info = json!({ "order": 0.5, "org.example.color": "blue", "org.example.shape": null });
	let url = tag_url(client, user, room, "u.colored");
	let reply = client.request(Method::PUT, &url, &info).await?;

	answered(reply, StatusCode::OK).await?;

	assert_eq!(listed_tags(client, user, room).await?["u.colored"], info);

	let reply = client
		.request(Method::GET, &client.url("sync?timeout=0"), &json!({}))
		.await?;

	let sync: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;
	let events = &sync["rooms"]["join"][room.as_str()]["account_data"]["events"];
	let synced = events
		.as_array()
		.into_iter()
		.flatten()
		.find(|event| event["type"] == "m.tag")
		.map(|event| &event["content"]["tags"]["u.colored"]);

	assert_eq!(synced, Some(&info), "{events}");

	let reply = client
		.request(Method::DELETE, &url, &json!({}))
		.await?;

	answered(reply, StatusCode::OK).await?;

	Ok(())
}

// A client can store the whole event through its account data, unreadable tags included.
#[tracing::instrument(level = "debug", skip_all)]
async fn an_unreadable_tag_hides_no_other(
	client: &Client<'_>,
	user: &UserId,
	room: &RoomId,
) -> Result {
	let kind = RoomAccountDataEventType::Tag;
	let kept = json!({ "order": 0.25 });
	let stored = |tags: Value| json!({ "type": kind, "content": { "tags": tags } });
	let data = &client.services.account_data;

	let mixed = stored(json!({ "u.broken": { "order": [] }, "u.kept": kept, "u.text": "x" }));

	data.update(Some(room), user, kind.clone(), &mixed)
		.await?;

	assert_eq!(listed_tags(client, user, room).await?, json!({ "u.kept": kept }));

	let none = stored(json!({}));

	data.update(Some(room), user, kind.clone(), &none)
		.await?;

	assert_eq!(listed_tags(client, user, room).await?, json!({}));

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn listed_tags(client: &Client<'_>, user: &UserId, room: &RoomId) -> Result<Value> {
	let url = tag_url(client, user, room, "");
	let reply = client
		.request(Method::GET, &url, &json!({}))
		.await?;

	let body = answered(reply, StatusCode::OK).await?;
	let listed: Value = serde_json::from_str(&body)?;
	let tags = listed["tags"].clone();

	Ok(tags)
}

/// A tag name takes 255 bytes and no more, however few characters it has.
///
/// The limit holds for `m.tag` written whole as account data too. A name stored
/// over it can still be deleted, even if it starts with `!` as a room ID does.
#[tracing::instrument(level = "debug", skip_all)]
async fn bounds_tag_names(client: &Client<'_>, user: &UserId, room: &RoomId) -> Result {
	let services = client.services;
	let longest = format!("u.x{}", "\u{e9}".repeat(126));
	let over = format!("!.{}", "\u{e9}".repeat(127));

	assert_eq!((longest.len(), over.len(), over.chars().count()), (255, 256, 129));

	let whole = client.url(&path(user, Some(room), "m.tag"));
	let content = |name: &str| json!({ "tags": { name: {} } });
	let reply = client
		.request(Method::PUT, &whole, &content(&over))
		.await?;

	refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

	let reply = client
		.request(Method::PUT, &whole, &content(&longest))
		.await?;

	answered(reply, StatusCode::OK).await?;

	let [longest, over_url] = [&longest, &over].map(|tag| tag_url(client, user, room, tag));
	let reply = client
		.request(Method::PUT, &over_url, &json!({}))
		.await?;

	refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;

	let reply = client
		.request(Method::PUT, &longest, &json!({}))
		.await?;

	answered(reply, StatusCode::OK).await?;

	let kind = RoomAccountDataEventType::Tag;
	let event = json!({ "type": kind, "content": { "tags": { over: {} } } });

	services
		.account_data
		.update(Some(room), user, kind, &event)
		.await?;

	let reply = client
		.request(Method::DELETE, &over_url, &json!({}))
		.await?;

	answered(reply, StatusCode::OK).await?;

	assert!(tags(services, user, room).await?.is_empty(), "the long name was kept");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn deletion_is_announced(client: &Client<'_>) -> Result {
	let url = client.client_url("", "versions");
	let reply = client
		.request(Method::GET, &url, &json!({}))
		.await?;

	let versions: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;
	let features = &versions["unstable_features"];

	assert_eq!(features["org.matrix.msc3391"], true, "{features}");

	Ok(())
}

/// The room's `initialSync` lists what the user kept there and nothing deleted.
///
/// The kept item shows that the list was read, where an empty one would not.
#[tracing::instrument(level = "debug", skip_all)]
async fn initial_sync_leaves_it_out(client: &Client<'_>, user: &UserId) -> Result {
	const KEPT: &str = "org.example.kept";

	let services = client.services;
	let room = client.create_room(&json!({})).await?;

	for kind in [KIND, KEPT] {
		seed(services, user, Some(&room), kind).await?;
	}

	let path = path(user, Some(&room), KIND);
	let (status, body) = request(client, Method::DELETE, &path, None).await?;

	assert_eq!(status, StatusCode::OK, "{body}");

	let path = format!("rooms/{room}/initialSync");
	let (status, body) = request(client, Method::GET, &path, None).await?;

	assert_eq!(status, StatusCode::OK, "{body}");

	let events = &body["account_data"];
	let kinds: Vec<_> = events
		.as_array()
		.expect("account data events")
		.iter()
		.map(|event| &event["type"])
		.collect();

	assert_eq!(kinds, [KEPT], "{events}");

	Ok(())
}

/// The URL of one tag, or of the user's whole list when the tag is empty.
///
/// The list has no trailing slash of its own, which the router would not match.
fn tag_url(client: &Client<'_>, user: &UserId, room: &RoomId, tag: &str) -> String {
	let path = format!("user/{user}/rooms/{room}/tags/{tag}");

	client.url(path.trim_end_matches('/'))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn tags(services: &Services, user: &UserId, room: &RoomId) -> Result<Tags> {
	services
		.account_data
		.get_room_tags(user, room)
		.await
		.optional()
		.map(Option::unwrap_or_default)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn tag_rows(
	services: &Services,
	[own, other]: [&UserId; 2],
	room: &RoomId,
) -> Result<[Value; 2]> {
	let data = &services.account_data;
	let kind = RoomAccountDataEventType::Tag;

	let own = data.get_room(room, own, kind.clone()).await?;
	let other = data.get_room(room, other, kind).await?;

	Ok([own, other])
}
