#![cfg(test)]

use std::{
	net::TcpListener,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use axum::{
	Json, Router,
	extract::State,
	http::{StatusCode, Uri},
	response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	itertools::Itertools,
	ruma::{
		OwnedServerName, OwnedUserId, RoomId, ServerName, UserId,
		events::room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	restricted::restricted,
	stub::{Stub, serve, server_name},
};

mod client;
mod fixture;

#[path = "client/private_room.rs"]
mod private_room;

#[path = "client/restricted.rs"]
mod restricted;

#[path = "fixture/stub.rs"]
mod stub;

const ALICE_TOKEN: &str = "restricted-join-fallback-alice-access-token";
const BOB_TOKEN: &str = "restricted-join-fallback-bob-access-token";
const MAKE_JOIN: &str = "/make_join/";
const SEND_JOIN: &str = "/send_join/";
const FIRST: &str = "127.0.0.1";
const LAST: &str = "127.0.0.2";

/// Has a resident bound to [`LAST`] asked after every other.
///
/// The servers a request names are otherwise asked in random order, which would
/// let the good resident answer before the refused one is reached.
const LAST_ASKED: &str = r#"rooms.joins.deprioritize_servers=["^127\\.0\\.0\\.2$"]"#;

/// A resident server whose join template names one authoriser, or none.
///
/// It answers a make_join with its template, or a refusal when it has none, and
/// any other request with an empty success. It notes whether a make_join or a send_join ever reached it.
struct Resident {
	name: OwnedServerName,
	template: Option<Value>,
	make_join: AtomicBool,
	send_join: AtomicBool,
}

/// A restricted join refused here is not sent on a local user's authority.
///
/// The join reaches a remote resident only after this server refused it, and a
/// template naming a local user as its authoriser ends it with that refusal,
/// unchanged, before any send_join. A template naming one of the resident's
/// own users, or no authoriser at all, is still sent back as a send_join, which
/// shows the stub sees one when it comes. A template for another user's join is
/// refused, and the join goes on to the next resident. A resident's own refusal
/// of the user is what the user reads.
#[test]
fn local_authority_stays_out_of_remote_join_fallbacks() -> Result {
	let options = stub::OPTIONS.into_iter().chain([LAST_ASKED]);

	boot("restricted-join-fallback", options, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let alice = register(services, "alice", ALICE_TOKEN).await?;

	let bob = register(services, "bob", BOB_TOKEN).await?;
	let owner = Client { services, base, token: ALICE_TOKEN };
	let joiner = Client { services, base, token: BOB_TOKEN };
	let allowed = owner.create_private_room().await?;

	let room_id = owner.create_room(&restricted(&allowed)).await?;
	let (local_authority, _local_stub) =
		resident(services, &room_id, &bob, FIRST, |_| Ok(Some(alice.clone()))).await?;

	let (remote_authority, _remote_stub) = resident(services, &room_id, &bob, FIRST, |name| {
		Ok(Some(UserId::parse_with_server_name("member", name)?))
	})
	.await?;

	let (refused, _refused_stub) =
		resident(services, &room_id, &alice, FIRST, |_| Ok(None)).await?;

	let (refuses, _refuses_stub) = refusing(services).await?;
	let (no_authority, _no_stub) = resident(services, &room_id, &bob, LAST, |_| Ok(None)).await?;

	let refusal = join(&joiner, &room_id, &[]).await?;
	let fallback = join(&joiner, &room_id, &[&local_authority]).await?;

	assert_eq!(refusal.0, StatusCode::FORBIDDEN, "{}", refusal.1);
	assert_eq!(fallback, refusal);
	assert!(
		local_authority.make_join.load(Ordering::Relaxed),
		"the fallback never reached the resident"
	);

	assert!(
		!local_authority.send_join.load(Ordering::Relaxed),
		"a join a local user authorised was sent"
	);

	let refused_there = join(&joiner, &room_id, &[&refuses]).await?;

	assert_eq!(refused_there.0, StatusCode::FORBIDDEN, "{}", refused_there.1);
	assert_ne!(refused_there, refusal, "the resident's refusal was withheld");

	join(&joiner, &room_id, &[&remote_authority]).await?;

	assert!(
		remote_authority.send_join.load(Ordering::Relaxed),
		"a join the resident's own user authorised was not sent"
	);

	join(&joiner, &room_id, &[&no_authority, &refused]).await?;

	assert!(
		refused.make_join.load(Ordering::Relaxed),
		"the resident with another user's template was not asked first"
	);

	assert!(
		!refused.send_join.load(Ordering::Relaxed),
		"a join was sent on another user's template"
	);

	assert!(
		no_authority.send_join.load(Ordering::Relaxed),
		"a join naming no authoriser was not sent"
	);

	Ok(())
}

/// Starts a resident on a loopback address, whose template is the user's join
/// of the room.
///
/// The authoriser the template names, if any, is chosen from the resident's own
/// server name, known only once its listener is bound. The template carries only what building the join needs, in the room version
/// rooms here default to.
async fn resident<Authoriser>(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	address: &str,
	authoriser: Authoriser,
) -> Result<(Arc<Resident>, Stub)>
where
	Authoriser: FnOnce(&ServerName) -> Result<Option<OwnedUserId>>,
{
	let (listener, name) = bound(address)?;
	let content = RoomMemberEventContent {
		join_authorized_via_users_server: authoriser(&name)?,
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	let template = json!({
		"room_version": services.server.config.rooms.default_version,
		"event": {
			"type": "m.room.member",
			"room_id": room_id,
			"sender": user_id,
			"state_key": user_id,
			"content": content,
			"prev_events": [],
			"auth_events": [],
			"depth": 1,
		},
	});

	serving(services, listener, name, Some(template)).await
}

#[tracing::instrument(level = "debug")]
fn bound(address: &str) -> Result<(TcpListener, OwnedServerName)> {
	let listener = TcpListener::bind((address, 0))?;
	let name = server_name(&listener)?;

	Ok((listener, name))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn refusing(services: &Services) -> Result<(Arc<Resident>, Stub)> {
	let (listener, name) = bound(FIRST)?;

	serving(services, listener, name, None).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn serving(
	services: &Services,
	listener: TcpListener,
	name: OwnedServerName,
	template: Option<Value>,
) -> Result<(Arc<Resident>, Stub)> {
	let resident = Arc::new(Resident {
		name,
		template,
		make_join: AtomicBool::default(),
		send_join: AtomicBool::default(),
	});

	let app = Router::new()
		.fallback(answer)
		.with_state(resident.clone());

	let stub = serve(services, listener, app).await?;

	Ok((resident, stub))
}

async fn answer(State(resident): State<Arc<Resident>>, uri: Uri) -> Response {
	let path = uri.path();
	let make_join = path.contains(MAKE_JOIN);

	resident
		.make_join
		.fetch_or(make_join, Ordering::Relaxed);

	resident
		.send_join
		.fetch_or(path.contains(SEND_JOIN), Ordering::Relaxed);

	if make_join {
		let refusal = json!({ "errcode": "M_FORBIDDEN", "error": "You are not wanted here." });

		return match &resident.template {
			| Some(template) => Json(template).into_response(),
			| None => (StatusCode::FORBIDDEN, Json(refusal)).into_response(),
		};
	}

	Json(json!({})).into_response()
}

/// Joins the room as the client, through the given residents if any.
///
/// The status and body come back for the case to compare, since a refusal is
/// the outcome under test.
async fn join(
	client: &Client<'_>,
	room_id: &RoomId,
	via: &[&Resident],
) -> Result<(StatusCode, Value)> {
	let query = via
		.iter()
		.map(|resident| format!("via={}", resident.name))
		.join("&");

	let path = format!("join/{room_id}?{query}");
	let response = client
		.post_url(&client.url(&path), &json!({}))
		.await?;

	let status = response.status();
	let body = response.json().await?;

	Ok((status, body))
}
