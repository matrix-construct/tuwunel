//! Space listings over HTTP, as a user, a peer and an admin read them.
//!
//! Every test builds its spaces through the client API. A stand-in server
//! answers for the rooms this server is not in.

use std::{
	net::TcpListener,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering::SeqCst},
	},
};

use axum::{
	Json, Router,
	extract::{Path, State},
	http::StatusCode,
	routing::get,
};
use futures::TryStreamExt;
use reqwest::Response;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, err, implement,
	itertools::Itertools,
	ruma::{OwnedRoomId, OwnedServerName, OwnedUserId, RoomId, ServerName},
	utils::stream::IterStream,
};
use tuwunel_service::Services;

use super::{
	client::{Client, accepted, register},
	fixture::boot,
	stub::{self, Stub, serve, server_name},
};

mod access;
#[cfg(feature = "synapse_admin")]
mod admin;
mod children;
mod cleared;
mod ends;
mod filter;
mod order;
mod paging;
mod refusals;

const OWNER_TOKEN: &str = "hierarchy-listing-owner-token-000000001";

const READER_TOKEN: &str = "hierarchy-listing-reader-token-00000001";

// Parallel boots share one tracing registry, which holds at most 4096 threads.
const POOL_CAP: &str = "database.pool.max_workers=64";

/// One booted server with two of its users, and the stand-in beside it.
///
/// The owner makes the rooms. The reader is in none of them until a test says
/// so.
struct World<'a> {
	services: &'a Services,
	owner: Client<'a>,
	reader: Client<'a>,
	reader_id: OwnedUserId,
	standin: Standin,
}

/// A server that answers `/hierarchy` for any room it is asked about.
///
/// What it says of a room follows from the room's ID; `asked` counts the
/// requests for rooms it has no answer to.
struct Standin {
	name: OwnedServerName,
	asked: Arc<AtomicUsize>,
	_stub: Stub,
}

#[tracing::instrument(level = "debug", skip_all)]
fn boot_world<Exercise>(name: &str, exercise: Exercise) -> Result
where
	Exercise: AsyncFnOnce(&World<'_>) -> Result,
{
	let options = stub::OPTIONS
		.into_iter()
		.chain(["logging.enable=false", POOL_CAP]);

	boot(name, options, async move |services, base| {
		let client = |token| Client { services, base, token };
		let reader_id = register(services, "reader", READER_TOKEN).await?;
		let standin = standin(services).await?;

		register(services, "owner", OWNER_TOKEN).await?;

		let world = World {
			services,
			owner: client(OWNER_TOKEN),
			reader: client(READER_TOKEN),
			reader_id,
			standin,
		};

		// size firewall
		Box::pin(exercise(&world)).await
	})
}

#[tracing::instrument(level = "debug", skip_all)]
async fn standin(services: &Services) -> Result<Standin> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let name = server_name(&listener)?;
	let asked = Arc::new(AtomicUsize::new(0));
	let app = Router::new()
		.route("/_matrix/federation/v1/hierarchy/{room_id}", get(answer))
		.with_state(asked.clone());

	let stub = serve(services, listener, app).await?;

	Ok(Standin { name, asked, _stub: stub })
}

/// Answers for a room by the first word of its ID.
///
/// A `silent` room has no answer. A `space` and a `plain` room both name the
/// children `behind` and `ahead`, against their order, and two that no server is
/// given for. `readable` and `hidden` are invite-only rooms. Any other is public,
/// a room without a server in its ID included.
async fn answer(
	State(asked): State<Arc<AtomicUsize>>,
	Path(room_id): Path<String>,
) -> (StatusCode, Json<Value>) {
	let (name, server) = room_id
		.trim_start_matches('!')
		.split_once(':')
		.unwrap_or(("elsewhere", ""));

	let kind = name.split('-').next().unwrap_or_default();

	if kind == "silent" {
		asked.fetch_add(1, SeqCst);

		return (StatusCode::BAD_GATEWAY, Json(json!({})));
	}

	let children = [
		("behind", json!({ "via": [server], "order": "b" })),
		("ahead", json!({ "via": [server], "order": "a" })),
		("unrouted", json!({ "via": [] })),
		("cleared", json!({})),
	];

	let children = children
		.into_iter()
		.filter(|_| ["space", "plain"].contains(&kind))
		.map(|(name, content)| {
			json!({
				"type": "m.space.child",
				"state_key": format!("!{name}:{server}"),
				"sender": format!("@owner:{server}"),
				"origin_server_ts": 1,
				"content": content,
			})
		})
		.collect::<Vec<_>>();

	let invite_only = ["readable", "hidden"].contains(&kind);
	let room = json!({
		"room_id": room_id,
		"name": name,
		"room_type": kind.eq("space").then_some("m.space"),
		"join_rule": if invite_only { "invite" } else { "public" },
		"world_readable": kind == "readable",
		"guest_can_join": false,
		"num_joined_members": 1,
		"children_state": children,
	});

	let answer = json!({ "room": room, "children": [], "inaccessible_children": [] });

	(StatusCode::OK, Json(answer))
}

#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn space_of_one(&self) -> Result<OwnedRoomId> {
	let space_id = self.owner.create_room(&space("root")).await?;

	self.child(&space_id, &public("one"), "a").await?;

	Ok(space_id)
}

#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn banned_space(&self) -> Result<OwnedRoomId> {
	let space_id = self.owner.create_room(&space("root")).await?;

	self.owner
		.act_on(&space_id, "ban", &self.reader_id)
		.await?;

	Ok(space_id)
}

#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn link_remote(&self, parent: &RoomId, name: &str, order: &str) -> Result<OwnedRoomId> {
	let child = self.standin.room(name)?;

	self.link(parent, &child, &self.standin.name, order)
		.await?;

	Ok(child)
}

impl Standin {
	fn room(&self, name: &str) -> Result<OwnedRoomId> {
		Ok(RoomId::parse(format!("!{name}:{}", self.name))?)
	}
}

#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn child(&self, parent: &RoomId, body: &Value, order: &str) -> Result<OwnedRoomId> {
	let child = self.owner.create_room(body).await?;

	self.link_local(parent, &child, order).await?;

	Ok(child)
}

#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn link_local(&self, parent: &RoomId, child: &RoomId, order: &str) -> Result {
	let ours = self.services.globals.server_name();

	self.link(parent, child, ours, order).await
}

#[implement(World, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn link(&self, parent: &RoomId, child: &RoomId, via: &ServerName, order: &str) -> Result {
	let content = json!({ "via": [via], "order": order });

	self.owner
		.put_state(parent, "m.space.child", child.as_str(), &content)
		.await
		.map(drop)
}

fn space(name: &str) -> Value {
	json!({
		"name": name,
		"preset": "public_chat",
		"creation_content": { "type": "m.space" },
	})
}

fn public(name: &str) -> Value { room(name, "public_chat") }

fn private(name: &str) -> Value { room(name, "private_chat") }

fn room(name: &str, preset: &str) -> Value { json!({ "name": name, "preset": preset }) }

#[tracing::instrument(level = "debug", skip_all)]
async fn page(client: &Client<'_>, room_id: &RoomId, query: &str) -> Result<Value> {
	let response = listing(client, room_id, query).await?;

	accepted(response).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn listing(client: &Client<'_>, room_id: &RoomId, query: &str) -> Result<Response> {
	let path = format!("rooms/{room_id}/hierarchy?{query}");

	client
		.get_url(&client.client_url("v1/", &path))
		.await
}

/// Writes a page token for the rooms, in the format it has always had.
///
/// Their short IDs come before the default limit of 10, the default depth of 3
/// and `suggested_only` as `false`.
#[tracing::instrument(level = "debug", skip_all)]
async fn token_of(world: &World<'_>, room_ids: &[OwnedRoomId]) -> Result<String> {
	let short = &world.services.short;
	let short_ids: Vec<_> = room_ids
		.iter()
		.try_stream()
		.and_then(async |room_id| short.get_shortroomid(room_id).await)
		.try_collect()
		.await?;

	Ok(format!("{}_10_3_false", short_ids.iter().join(",")))
}

fn names(page: &Value) -> Vec<&str> {
	rooms(page)
		.filter_map(|room| room["name"].as_str())
		.collect()
}

fn rooms(page: &Value) -> impl Iterator<Item = &Value> {
	page["rooms"].as_array().into_iter().flatten()
}

fn children_of<'a>(page: &'a Value, name: &str) -> Result<Vec<&'a str>> {
	let room = rooms(page)
		.find(|room| room["name"] == name)
		.ok_or_else(|| err!("{name} is not listed"))?;

	Ok(state_keys(room))
}

fn state_keys(room: &Value) -> Vec<&str> {
	room["children_state"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|child| child["state_key"].as_str())
		.collect()
}
