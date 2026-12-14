//! Antispam receivers are asked before a user creates, names or publishes a
//! room.
//!
//! One receiver `c` enables the three room callbacks, each failing closed.
//! Each case checks the requests `c` saw, then the client's answer. When `c`
//! refuses to publish a room created public, the room is created unlisted, and
//! an admin's actions are never asked about.

#![cfg(test)]

use std::{
	future::ready,
	net::TcpListener,
	pin::{Pin, pin},
	time::Duration,
};

use futures::future::{Either, select};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result, err, implement,
	ruma::{OwnedUserId, RoomId},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	client::{Client, accepted, field, poll_until, register},
	fixture::boot,
	receiver::{Answer, Receivers, serve},
	refused::refused,
};

mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;
#[path = "client/event.rs"]
mod event;
#[path = "client/get.rs"]
mod get;
#[path = "client/put.rs"]
mod put;
#[expect(dead_code)] // Redirects and the arrival order are not driven here.
#[path = "antispam/receiver.rs"]
mod receiver;
#[path = "client/refused.rs"]
mod refused;

const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;

const DENIED: &str = "No rooms";

/// How long a message may take while an ask is held.
const WAIT: Duration = Duration::from_secs(2);

const ALICE: &str = "antispam-rooms-alice-client-access-token";
const BOB: &str = "antispam-rooms-bob-client-access-token";
const ADMIN: &str = "antispam-rooms-admin-client-access-token";

struct Harness<'a> {
	services: &'a Services,
	receivers: &'a Receivers,
	alice: Client<'a>,
	bob: Client<'a>,
	admin: Client<'a>,
	alice_id: OwnedUserId,
	bob_id: OwnedUserId,
}

#[test]
fn receivers_are_asked_before_rooms_are_created_named_or_published() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let stub = format!("http://{}", listener.local_addr()?);
	let options = [
		format!("antispam.c.base_url=\"{stub}/c\""),
		"antispam.c.authorization=\"c-secret\"".to_owned(),
		"antispam.c.enabled_callbacks=[\"user_may_create_room\", \
		 \"user_may_create_room_alias\", \"user_may_publish_room\"]"
			.to_owned(),
		"antispam.c.fail_open={ user_may_create_room = false, user_may_create_room_alias = \
		 false, user_may_publish_room = false }"
			.to_owned(),
		"admin.room.create=true".to_owned(),
		"registration.grant_admin_to_first_user=false".to_owned(),
	];

	boot(
		"antispam_rooms",
		options.iter().map(String::as_str),
		async |services: &Services, base: &str| exercise(services, base, listener).await,
	)
}

async fn exercise(services: &Services, base: &str, listener: TcpListener) -> Result {
	let (receivers, _stub) = serve(services, listener).await?;
	let alice_id = register(services, "alice", ALICE).await?;
	let bob_id = register(services, "bob", BOB).await?;
	let admin_id = register(services, "admin", ADMIN).await?;

	// The grant builds the admin room directly, so nothing is asked.
	services.admin.make_user_admin(&admin_id).await?;
	receivers.quiet()?;

	let client = |token| Client { services, base, token };
	let h = Harness {
		services,
		receivers: &receivers,
		alice: client(ALICE),
		bob: client(BOB),
		admin: client(ADMIN),
		alice_id,
		bob_id,
	};

	h.creations().await?;
	h.held_creation().await?;
	h.upgrades().await?;
	h.aliases().await?;
	h.publications().await?;
	h.exemption().await?;

	receivers.quiet()
}

/// A creation asks `c`, and a deny or a fault refuses it before any room
/// exists.
///
/// An alias given at creation is asked once the creation is allowed, before
/// the room exists; its refusal leaves neither the room nor the alias.
#[implement(Harness, params = "<'_>")]
async fn creations(&self) -> Result {
	let Self { receivers, alice, .. } = self;
	let empty = json!({});
	let rooms = self.joined().await?;
	let response = create(alice, &empty).await?;

	self.asked_creation().await?;

	receivers.quiet()?;
	answered(response, StatusCode::OK).await?;

	receivers.script("c", deny(DENIED));
	self.refused_creation("M_FORBIDDEN", &format!("M_FORBIDDEN: {DENIED}"))
		.await?;

	receivers.script("c", allow());
	receivers.script("c", deny(DENIED));

	let alias = self.alias("spam");
	let response = create(alice, &json!({ "room_alias_name": "spam" })).await?;

	self.asked_creation().await?;
	self.asked_alias(&alias).await?;

	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	assert!(!self.resolves(&alias).await?, "the refused alias resolves");

	receivers.script("c", Answer::Json(StatusCode::INTERNAL_SERVER_ERROR, json!({})));
	self.refused_creation(
		"M_UNKNOWN",
		"M_UNKNOWN: The server's antispam service is unavailable.",
	)
	.await?;

	assert_eq!(self.joined().await?, rooms.saturating_add(1), "a refused creation left a room");

	receivers.quiet()
}

#[implement(Harness, params = "<'_>")]
async fn refused_creation(&self, errcode: &str, text: &str) -> Result {
	let response = create(&self.alice, &json!({})).await?;

	self.asked_creation().await?;

	let body = refused(response, FORBIDDEN, errcode).await?;

	assert_eq!(body["error"], text);

	Ok(())
}

/// A creation whose alias ask is held takes no count meanwhile.
///
/// The creation's own ask is answered first, so both asks are shown to come
/// before the count. A count held by the creation would keep Alice's message,
/// and every other later write, from readers until the receiver answered.
#[implement(Harness, params = "<'_>")]
async fn held_creation(&self) -> Result {
	let Self { receivers, alice, .. } = self;
	let room = alice.create_room(&json!({})).await?;

	self.asked_creation().await?;
	receivers.script("c", allow());

	let body = json!({ "room_alias_name": "held" });
	let response = self
		.held(pin!(create(alice, &body)), &room, "held")
		.await?;

	self.asked_creation().await?;

	let alias = self.alias("held");

	self.asked_alias(&alias).await?;

	answered(response, StatusCode::OK).await?;

	receivers.quiet()
}

/// An upgrade asks `c` as a creation does, before the old room's lock.
///
/// A refused upgrade leaves the old room without a tombstone, and a message to
/// the old room is not held behind an upgrade whose ask is.
#[implement(Harness, params = "<'_>")]
async fn upgrades(&self) -> Result {
	let Self { receivers, alice, .. } = self;
	let room = alice.create_room(&json!({})).await?;
	let other = alice.create_room(&json!({})).await?;

	self.asked_creation().await?;
	self.asked_creation().await?;

	let response = upgrade(alice, &room).await?;

	self.asked_creation().await?;

	answered(response, StatusCode::OK).await?;

	receivers.script("c", deny(DENIED));

	let response = upgrade(alice, &other).await?;

	self.asked_creation().await?;
	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	assert!(!self.tombstoned(&other).await?, "the refused upgrade left a tombstone");

	let response = self
		.held(pin!(upgrade(alice, &other)), &other, "lock")
		.await?;

	self.asked_creation().await?;
	answered(response, StatusCode::OK).await?;

	receivers.quiet()
}

/// A new alias asks `c` with the alias.
///
/// An allowed alias resolves, and a refused one is left unset.
#[implement(Harness, params = "<'_>")]
async fn aliases(&self) -> Result {
	let Self { receivers, alice, .. } = self;
	let room = alice.create_room(&json!({})).await?;

	self.asked_creation().await?;

	let first = self.alias("a1");
	let response = self.put_alias(&first, &room).await?;

	answered(response, StatusCode::OK).await?;
	assert!(self.resolves(&first).await?, "the allowed alias does not resolve");

	receivers.script("c", deny(DENIED));

	let second = self.alias("a2");
	let response = self.put_alias(&second, &room).await?;

	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	assert!(!self.resolves(&second).await?, "the refused alias resolves");

	receivers.quiet()
}

#[implement(Harness, params = "<'_>")]
async fn put_alias(&self, alias: &str, room: &RoomId) -> Result<Response> {
	let response = set_alias(&self.alice, alias, room).await?;

	self.asked_alias(alias).await?;

	Ok(response)
}

/// Publishing asks `c`, and unpublishing does not.
///
/// A room created public whose publication is refused exists, unlisted.
#[implement(Harness, params = "<'_>")]
async fn publications(&self) -> Result {
	let Self { receivers, alice, .. } = self;
	let room = alice.create_room(&json!({})).await?;

	self.asked_creation().await?;
	receivers.script("c", deny(DENIED));

	let response = set_visibility(alice, &room, "public").await?;

	self.asked_publication(&room).await?;

	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	assert_eq!(self.visibility(&room).await?, "private");

	let response = set_visibility(alice, &room, "private").await?;

	receivers.quiet()?;
	answered(response, StatusCode::OK).await?;

	let response = set_visibility(alice, &room, "public").await?;

	self.asked_publication(&room).await?;

	answered(response, StatusCode::OK).await?;
	assert_eq!(self.visibility(&room).await?, "public");

	receivers.script("c", allow());
	receivers.script("c", deny(DENIED));

	let public = alice
		.create_room(&json!({ "visibility": "public" }))
		.await?;

	self.asked_creation().await?;

	self.asked_publication(&public).await?;

	assert_eq!(self.visibility(&public).await?, "private");
	assert!(!self.listed(&public).await?, "the refused room is listed");

	receivers.quiet()
}

/// An admin creates, names, upgrades and publishes a room unasked.
///
/// Bob's creation after them is asked, so `c` still enables the callbacks.
#[implement(Harness, params = "<'_>")]
async fn exemption(&self) -> Result {
	let Self { receivers, admin, bob, bob_id, .. } = self;
	let room = admin
		.create_room(&json!({ "room_alias_name": "exempt", "visibility": "public" }))
		.await?;

	let alias = self.alias("exempt2");
	let response = set_alias(admin, &alias, &room).await?;

	answered(response, StatusCode::OK).await?;

	let upgraded = accepted(upgrade(admin, &room).await?).await?;
	let replacement = RoomId::parse(field(&upgraded, "replacement_room")?)?;
	let response = set_visibility(admin, &replacement, "public").await?;

	answered(response, StatusCode::OK).await?;
	receivers.quiet()?;

	let response = create(bob, &json!({})).await?;

	self.asked("user_may_create_room", json!({ "user_id": bob_id }))
		.await?;

	answered(response, StatusCode::OK).await?;

	receivers.quiet()
}

/// Runs the action with `c`'s next ask parked, and sends Alice's message to
/// the room while the ask is held.
///
/// The action is resumed only once `c` holds its ask, so the message races
/// the held ask alone. Alice's message must be readable before `meanwhile`
/// releases the ask; the action's answer is then returned for the caller.
#[implement(Harness, params = "<'_>")]
async fn held<Action>(
	&self,
	action: Pin<&mut Action>,
	room: &RoomId,
	txn_id: &str,
) -> Result<Response>
where
	Action: Future<Output = Result<Response>>,
{
	let Self { receivers, .. } = self;

	receivers.script("c", Answer::Park);

	let action = match select(action, pin!(receivers.arrived.notified())).await {
		| Either::Left((done, _)) => return Err!("the ask was not held: {done:?}"),
		| Either::Right(((), action)) => action,
	};

	let readable = self.meanwhile(room, txn_id).await;
	let response = action.await;

	assert!(readable?, "the message stayed unreadable while the ask was held");

	response
}

/// Sends Alice's message to the room while `c` holds an ask, then releases it.
///
/// The message must be sent within `WAIT`, and is awaited either way before
/// anything is judged. Returns whether every write dispatched by then became
/// readable before the release.
#[implement(Harness, params = "<'_>")]
async fn meanwhile(&self, room: &RoomId, txn_id: &str) -> Result<bool> {
	let Self { services, receivers, alice, .. } = self;
	let send = pin!(alice.send_text(room, txn_id, "meanwhile"));
	let deadline = pin!(sleep(WAIT));
	let sent = select(send, deadline).await;
	let dispatched = services.globals.pending_count().end;
	let readable =
		poll_until(WAIT, || ready(services.globals.current_count() >= dispatched)).await;

	receivers.release.notify_one();

	match sent {
		| Either::Left((sent, _)) => sent.map(|_| readable),
		| Either::Right(((), send)) => send
			.await
			.and_then(|_| Err!("the message waited on the held ask")),
	}
}

/// Pops `c`'s next request and checks it whole.
///
/// Its method, path, bearer secret and content type must be the receiver's,
/// and its body exactly the one expected.
#[implement(Harness, params = "<'_>")]
async fn asked(&self, callback: &str, expected: Value) -> Result {
	let asked = self.receivers.next("c").await?;

	assert_eq!(asked.method, Method::POST, "{}", asked.path);
	assert_eq!(asked.path, format!("/c/{callback}"));
	assert_eq!(asked.authorization.as_deref(), Some("Bearer c-secret"), "{}", asked.path);
	assert_eq!(asked.content_type.as_deref(), Some("application/json"), "{}", asked.path);
	assert_eq!(asked.body, expected, "{}", asked.path);

	Ok(())
}

#[implement(Harness, params = "<'_>")]
async fn asked_creation(&self) -> Result {
	self.asked("user_may_create_room", json!({ "user_id": self.alice_id }))
		.await
}

#[implement(Harness, params = "<'_>")]
async fn asked_alias(&self, alias: &str) -> Result {
	let body = json!({ "user_id": self.alice_id, "room_alias": alias });

	self.asked("user_may_create_room_alias", body)
		.await
}

#[implement(Harness, params = "<'_>")]
async fn asked_publication(&self, room: &RoomId) -> Result {
	let body = json!({ "user_id": self.alice_id, "room_id": room });

	self.asked("user_may_publish_room", body).await
}

#[implement(Harness, params = "<'_>")]
async fn resolves(&self, alias: &str) -> Result<bool> {
	let Self { alice, .. } = self;
	let response = alice.get_url(&alias_url(alice, alias)).await?;

	match response.status() {
		| StatusCode::OK => Ok(true),
		| StatusCode::NOT_FOUND => Ok(false),
		| status => Err!("resolving {alias} answered {status}"),
	}
}

#[implement(Harness, params = "<'_>")]
async fn visibility(&self, room: &RoomId) -> Result<Value> {
	let response = self
		.alice
		.get(&format!("directory/list/room/{room}"))
		.await?;

	Ok(response["visibility"].clone())
}

#[implement(Harness, params = "<'_>")]
async fn listed(&self, room: &RoomId) -> Result<bool> {
	let response = self.alice.get("publicRooms").await?;
	let listed = response["chunk"]
		.as_array()
		.ok_or_else(|| err!("the directory answered no chunk: {response}"))?
		.iter()
		.any(|entry| entry["room_id"] == room.as_str());

	Ok(listed)
}

#[implement(Harness, params = "<'_>")]
async fn tombstoned(&self, room: &RoomId) -> Result<bool> {
	let state = self
		.alice
		.get(&format!("rooms/{room}/state"))
		.await?;

	let tombstoned = state
		.as_array()
		.ok_or_else(|| err!("the room's state is not a list: {state}"))?
		.iter()
		.any(|event| event["type"] == "m.room.tombstone");

	Ok(tombstoned)
}

#[implement(Harness, params = "<'_>")]
async fn joined(&self) -> Result<usize> {
	let response = self.alice.get("joined_rooms").await?;
	let joined = response["joined_rooms"]
		.as_array()
		.ok_or_else(|| err!("joined_rooms answered no list: {response}"))?
		.len();

	Ok(joined)
}

#[implement(Harness, params = "<'_>")]
fn alias(&self, name: &str) -> String {
	format!("#{name}:{}", self.services.globals.server_name())
}

async fn create(client: &Client<'_>, body: &Value) -> Result<Response> {
	client
		.post_url(&client.url("createRoom"), body)
		.await
}

/// Upgrades the room to the server's default room version.
async fn upgrade(client: &Client<'_>, room: &RoomId) -> Result<Response> {
	let version = &client
		.services
		.server
		.config
		.rooms
		.default_version;

	let url = client.url(&format!("rooms/{room}/upgrade"));

	client
		.post_url(&url, &json!({ "new_version": version }))
		.await
}

async fn set_alias(client: &Client<'_>, alias: &str, room: &RoomId) -> Result<Response> {
	client
		.request(Method::PUT, &alias_url(client, alias), &json!({ "room_id": room }))
		.await
}

async fn set_visibility(
	client: &Client<'_>,
	room: &RoomId,
	visibility: &str,
) -> Result<Response> {
	let url = client.url(&format!("directory/list/room/{room}"));

	client
		.request(Method::PUT, &url, &json!({ "visibility": visibility }))
		.await
}

fn alias_url(client: &Client<'_>, alias: &str) -> String {
	let encoded = alias.replace('#', "%23");

	client.url(&format!("directory/room/{encoded}"))
}

fn allow() -> Answer { Answer::Json(StatusCode::OK, json!({})) }

fn deny(text: &str) -> Answer {
	Answer::Json(FORBIDDEN, json!({ "errcode": "M_FORBIDDEN", "error": text }))
}
