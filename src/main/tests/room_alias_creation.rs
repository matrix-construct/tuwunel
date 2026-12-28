//! A user creates room aliases only for rooms they are joined to, and no
//! creation replaces an alias another has taken.
//!
//! One receiver `c` is asked about each alias a plain user creates and, with
//! no answer queued, allows it, so each case also checks whether `c` was asked.
//! Holding one ask orders the race between two creations. An upgrade moves a
//! room's aliases to its replacement, and each keeps its creator.

#![cfg(test)]

use std::{net::TcpListener, pin::pin};

use futures::{
	StreamExt,
	future::{Either, select},
};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result, implement,
	result::NotFound,
	ruma::{ID_MAX_BYTES, OwnedRoomAliasId, OwnedRoomId, OwnedUserId, RoomAliasId, RoomId},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	appservice::{Bridge, register_appservice},
	client::{Client, field, register},
	fixture::boot,
	receiver::{Answer, Receivers, loopback, serve},
	refused::refused,
};

mod appservice;
mod client;
mod fixture;

#[path = "client/answered.rs"]
mod answered;
#[path = "client/membership.rs"]
mod membership;
#[path = "client/private_room.rs"]
mod private_room;
#[expect(dead_code)] // Redirects, JSON answers and the request details are not driven here.
#[path = "antispam/receiver.rs"]
mod receiver;
#[path = "client/refused.rs"]
mod refused;

const ALICE: &str = "room-alias-creation-alice-client-access-token";
const BOB: &str = "room-alias-creation-bob-client-access-token";
const ADMIN: &str = "room-alias-creation-admin-client-access-token";

const BRIDGE: Bridge<'static> = Bridge {
	id: "room-alias-creation",
	token: "room-alias-creation-bridge-token",
	sender_localpart: "alias_bridge",
	users: None,
	aliases: Some("^#reserved:.*$"),
};

struct Harness<'a> {
	services: &'a Services,
	receivers: &'a Receivers,
	alice: Client<'a>,
	bob: Client<'a>,
	admin: Client<'a>,
	alice_id: OwnedUserId,
}

#[test]
fn aliases_need_membership_and_are_never_replaced() -> Result {
	let (listener, stub) = loopback()?;
	let base_url = format!("antispam.c.base_url=\"{stub}/c\"");
	let options = [
		base_url.as_str(),
		"antispam.c.authorization=\"c-secret\"",
		"antispam.c.enabled_callbacks=[\"user_may_create_room_alias\"]",
	];

	boot("room_alias_creation", options, async |services: &Services, base: &str| {
		exercise(services, base, listener).await
	})
}

async fn exercise(services: &Services, base: &str, listener: TcpListener) -> Result {
	let (receivers, _stub) = serve(services, listener)?;
	let admin_id = register(services, "admin", ADMIN).await?;
	let alice_id = register(services, "alice", ALICE).await?;

	register(services, "bob", BOB).await?;
	services.admin.make_user_admin(&admin_id).await?;
	register_appservice(services, &BRIDGE).await?;

	let client = |token| Client { services, base, token };
	let h = Harness {
		services,
		receivers: &receivers,
		alice: client(ALICE),
		bob: client(BOB),
		admin: client(ADMIN),
		alice_id,
	};

	h.malformed_alias().await?;
	h.spaced_alias().await?;
	h.memberships().await?;
	h.reserved_alias().await?;
	h.concurrent_creation().await?;
	h.upgrade().await
}

/// A malformed or over-long alias is a bad parameter, whether looked up,
/// created or named by a new room.
///
/// It is refused before `c` is asked and before a room is built. The limit
/// counts bytes, and an alias right at it is made and found again.
#[implement(Harness, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn malformed_alias(&self) -> Result {
	let room = self.alice.create_private_room().await?;
	let body = json!({ "room_id": room });
	let server_name = self.services.globals.server_name();
	let long = format!("%23{}:{server_name}", "x".repeat(255));

	for alias in ["nonsense", &long] {
		let url = self.alice.url(&format!("directory/room/{alias}"));

		for method in [Method::GET, Method::PUT] {
			let reply = self.alice.request(method, &url, &body).await?;

			refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
		}
	}

	let affixes = format!("#:{server_name}").len();
	let longest = "x".repeat(ID_MAX_BYTES.saturating_sub(affixes));
	let over = longest.replacen('x', "\u{e9}", 1);
	let rooms = self.joined().await;
	let url = self.alice.url("createRoom");
	let reply = self
		.alice
		.post_url(&url, &json!({ "room_alias_name": over }))
		.await?;

	refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	assert_eq!(self.joined().await, rooms, "the refused creation left a room");

	self.receivers.quiet()?;

	let room = self
		.alice
		.create_room(&json!({ "room_alias_name": longest }))
		.await?;

	self.asked().await?;

	let url = self
		.alice
		.url(&format!("directory/room/%23{longest}:{server_name}"));

	let reply = self
		.alice
		.request(Method::GET, &url, &json!({}))
		.await?;

	let found: Value = serde_json::from_str(&answered(reply, StatusCode::OK).await?)?;

	assert_eq!(field(&found, "room_id")?, room, "the longest alias names another room");

	self.receivers.quiet()
}

/// A new room takes an alias with whitespace in it, which then resolves.
///
/// Only a colon and a NUL are barred from an alias's name.
#[implement(Harness, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn spaced_alias(&self) -> Result {
	let server_name = self.services.globals.server_name();
	let room = self
		.alice
		.create_room(&json!({ "room_alias_name": "the pub\u{3000}garden" }))
		.await?;

	self.asked().await?;

	let alias = RoomAliasId::parse(format!("#the pub\u{3000}garden:{server_name}"))?;

	assert_eq!(self.resolved(&alias).await?, Some(room), "{alias}");

	let rooms = self.joined().await;
	let url = self.alice.url("createRoom");

	for barred in ["the:pub", "the\0pub"] {
		let reply = self
			.alice
			.post_url(&url, &json!({ "room_alias_name": barred }))
			.await?;

		refused(reply, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	}

	assert_eq!(self.joined().await, rooms, "a refused creation left a room");

	self.receivers.quiet()
}

/// Bob is refused an alias for a room he is not joined to, before `c` is
/// asked.
///
/// A room that does not exist is refused like a private room he was never in,
/// and a room he left like one he never joined. The admin needs no membership
/// and is never asked about; Bob's alias for his own room is asked and allowed.
#[implement(Harness, params = "<'_>")]
async fn memberships(&self) -> Result {
	let Self { receivers, alice, bob, admin, .. } = self;
	let private = alice.create_private_room().await?;
	let public = alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let server_name = self.services.globals.server_name();
	let nowhere = RoomId::parse(format!("!nowhere:{server_name}"))?;

	bob.act(&public, "join").await?;
	bob.act(&public, "leave").await?;

	for (name, room) in [("intrude", &private), ("nowhere", &nowhere), ("departed", &public)] {
		self.refused_alias(bob, name, room).await?;
	}

	self.accepted_alias(admin, "admin_set", &private)
		.await?;

	receivers.quiet()?;

	let own = bob.create_private_room().await?;

	self.accepted_alias(bob, "own", &own).await?;
	self.asked().await?;

	receivers.quiet()
}

/// Bob is told that an appservice reserves an alias, joined to the room or not.
///
/// A membership refusal in its place would send him to join a room that still
/// could not take the alias.
#[implement(Harness, params = "<'_>")]
async fn reserved_alias(&self) -> Result {
	let Self { receivers, alice, bob, .. } = self;
	let private = alice.create_private_room().await?;
	let own = bob.create_private_room().await?;

	for room in [&private, &own] {
		let (alias, response) = self.create_alias(bob, "reserved", room).await?;

		refused(response, StatusCode::BAD_REQUEST, "M_EXCLUSIVE").await?;
		assert_eq!(self.resolved(&alias).await?, None, "the refused {alias} resolves");
	}

	self.refused_alias(bob, "unreserved", &private)
		.await?;

	receivers.quiet()
}

/// Alice's room creation is refused before her room is built when Bob takes
/// its alias while her alias ask is held.
///
/// Her ask comes after createRoom's early check of the alias, so only the
/// re-read under the alias's reservation sees Bob's alias. Bob's alias stands,
/// and his second creation of it is answered as a conflict.
#[implement(Harness, params = "<'_>")]
async fn concurrent_creation(&self) -> Result {
	let Self { receivers, alice, bob, .. } = self;
	let room = bob.create_private_room().await?;
	let rooms = self.joined().await;
	let url = alice.url("createRoom");
	let body = json!({ "room_alias_name": "launch" });
	let creation = pin!(alice.post_url(&url, &body));

	receivers.script("c", Answer::Park);

	let creation = match select(creation, pin!(receivers.arrived.notified())).await {
		| Either::Left((done, _)) => return Err!("the alias ask was not held: {done:?}"),
		| Either::Right(((), creation)) => creation,
	};

	let alias = self.accepted_alias(bob, "launch", &room).await?;

	receivers.release.notify_one();
	refused(creation.await?, StatusCode::BAD_REQUEST, "M_ROOM_IN_USE").await?;
	assert_eq!(self.resolved(&alias).await?.as_deref(), Some(&*room), "{alias} was replaced");
	assert_eq!(self.joined().await, rooms, "the refused creation left a room");

	let (_, response) = self.create_alias(bob, "launch", &room).await?;

	refused(response, StatusCode::CONFLICT, "M_UNKNOWN").await?;

	for _ in 0..3 {
		self.asked().await?;
	}

	receivers.quiet()
}

/// Upgrading a room moves its alias, which the old room then no longer lists.
///
/// Alice made the alias and still deletes it from outside the new room, though
/// the admin moved it. `c` is asked about her alias, never about its move.
#[implement(Harness, params = "<'_>")]
async fn upgrade(&self) -> Result {
	let Self { receivers, alice, admin, alice_id, .. } = self;
	let old = admin
		.create_room(&json!({ "preset": "private_chat", "room_version": "11" }))
		.await?;

	admin.admit(&old, alice, alice_id).await?;

	let alias = self
		.accepted_alias(alice, "upgraded", &old)
		.await?;

	self.asked().await?;

	let response = admin
		.post(&format!("rooms/{old}/upgrade"), &json!({ "new_version": "12" }))
		.await?;

	let new: OwnedRoomId = field(&response, "replacement_room")?.try_into()?;

	assert_eq!(self.resolved(&alias).await?.as_deref(), Some(&*new), "{alias} did not move");
	assert_eq!(self.listed(&new).await, [&*alias], "the new room does not list {alias}");
	assert!(self.listed(&old).await.is_empty(), "the old room still lists {alias}");

	let url = alice.url(&format!("directory/room/%23upgraded:{}", alias.server_name()));
	let response = alice
		.request(Method::DELETE, &url, &json!({}))
		.await?;

	answered(response, StatusCode::OK).await?;
	assert_eq!(self.resolved(&alias).await?, None, "the deleted {alias} resolves");

	receivers.quiet()
}

#[implement(Harness, params = "<'_>")]
async fn refused_alias(&self, client: &Client<'_>, name: &str, room: &RoomId) -> Result {
	let (alias, response) = self.create_alias(client, name, room).await?;

	refused(response, StatusCode::FORBIDDEN, "M_FORBIDDEN").await?;
	assert_eq!(self.resolved(&alias).await?, None, "the refused {alias} resolves");

	Ok(())
}

#[implement(Harness, params = "<'_>")]
async fn accepted_alias(
	&self,
	client: &Client<'_>,
	name: &str,
	room: &RoomId,
) -> Result<OwnedRoomAliasId> {
	let (alias, response) = self.create_alias(client, name, room).await?;

	answered(response, StatusCode::OK).await?;
	assert_eq!(self.resolved(&alias).await?.as_deref(), Some(room), "{alias} maps another room");

	Ok(alias)
}

#[implement(Harness, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn create_alias(
	&self,
	client: &Client<'_>,
	name: &str,
	room: &RoomId,
) -> Result<(OwnedRoomAliasId, Response)> {
	let server_name = self.services.globals.server_name();
	let alias = RoomAliasId::parse(format!("#{name}:{server_name}"))?;
	let url = client.url(&format!("directory/room/%23{name}:{server_name}"));
	let response = client
		.request(Method::PUT, &url, &json!({ "room_id": room }))
		.await?;

	Ok((alias, response))
}

#[implement(Harness, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn resolved(&self, alias: &RoomAliasId) -> Result<Option<OwnedRoomId>> {
	self.services
		.alias
		.resolve_local_alias(alias)
		.await
		.present()
}

#[implement(Harness, params = "<'_>")]
async fn listed(&self, room: &RoomId) -> Vec<OwnedRoomAliasId> {
	self.services
		.alias
		.local_aliases_for_room(room)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

#[implement(Harness, params = "<'_>")]
async fn asked(&self) -> Result {
	let asked = self.receivers.next("c").await?;

	assert_eq!(asked.path, "/c/user_may_create_room_alias");

	Ok(())
}

#[implement(Harness, params = "<'_>")]
async fn joined(&self) -> usize {
	self.services
		.state_cache
		.rooms_joined(&self.alice_id)
		.count()
		.await
}
