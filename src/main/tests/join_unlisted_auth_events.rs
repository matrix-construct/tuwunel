#![cfg(test)]

use std::{
	collections::BTreeMap,
	net::TcpListener,
	slice::from_ref,
	sync::{Arc, Mutex},
};

use axum::{
	Json, Router,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response},
	routing::{get, put},
};
use futures::future::pending;
use serde_json::{Value, from_value, json, to_value};
use tuwunel_core::{
	Result, err, implement,
	itertools::Itertools,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedServerName, OwnedUserId,
		RoomId, RoomVersionId, ServerName, UserId,
		signatures::{Ed25519KeyPair, hash_and_sign_event},
	},
};
use tuwunel_matrix::{event::gen_event_id, room_version::rules as room_version_rules};
use tuwunel_service::Services;

use self::{
	client::{Client, register},
	fixture::boot,
	server_keys::{key_document, key_pair},
	stub::{Stub, serve, server_name},
};

#[expect(dead_code)] // Every room is another server's, so none is created here.
mod client;

mod fixture;

#[expect(dead_code)] // No event here needs a second signature.
#[path = "fixture/server_keys.rs"]
mod server_keys;

#[path = "fixture/stub.rs"]
mod stub;

const TOKEN: &str = "join-unlisted-auth-events-bob-access-token";

/// What the boot sets beyond reaching a stub.
///
/// No notary is asked, and a join may fetch for half the request timeout, which
/// is ten seconds here.
const OPTIONS: [&str; 2] = ["federation.keys.trusted_servers=[]", "http.request_timeout=20"];

/// How many events a join asks for at once.
///
/// A silent resident sees this many requests and no more, provided that the
/// join misses more events than this.
const WIDTH: usize = 16;

type Event = (OwnedEventId, Value);

/// The events a resident serves by ID, and those it was asked for.
///
/// With no events to serve it never answers. The IDs asked for are in the order
/// the requests came.
struct Resident {
	events: Option<BTreeMap<OwnedEventId, Value>>,
	asked: Mutex<Vec<OwnedEventId>>,
}

/// A room whose resident does not serve yet.
///
/// It builds the room's events and signs each as its sender's server.
struct Room<'a> {
	services: &'a Services,
	id: OwnedRoomId,
	resident: OwnedServerName,
	key: Ed25519KeyPair,
	listener: TcpListener,
}

/// A room's member events as its resident holds them.
///
/// Carol accepted an invite and dave changed their name twice, so the state
/// cites events which are no longer state.
struct Members {
	state: Vec<Value>,
	replaced: [Event; 3],
	carol: OwnedUserId,
	dave: OwnedUserId,
}

struct Joined {
	room_id: OwnedRoomId,
	resident: Arc<Resident>,
	status: StatusCode,
}

/// A join asks its resident for the auth events the send_join response left out.
///
/// It asks for those only, checks each as it does the response's own, and
/// completes though the resident never answers.
#[test]
fn a_join_fetches_the_auth_events_its_response_left_out() -> Result {
	let options = stub::OPTIONS.into_iter().chain(OPTIONS);

	boot("join-unlisted-auth-events", options, exercise)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let bob = &register(services, "bob", TOKEN).await?;
	let client = &Client { services, base, token: TOKEN };

	replaced_memberships_are_fetched(client, bob).await?;
	a_complete_response_fetches_nothing(client, bob).await?;
	a_refused_event_is_not_fetched(client, bob).await?;
	a_forged_fetched_event_is_refused(client, bob).await?;
	a_silent_resident_does_not_hold_the_join(client, bob).await
}

/// Members whose state cites replaced events are in the room after the join.
///
/// Dave's current event cites a replaced one that cites another, so it takes a
/// second round. Each event is asked for once.
#[tracing::instrument(level = "debug", skip_all)]
async fn replaced_memberships_are_fetched(client: &Client<'_>, bob: &UserId) -> Result {
	let room = room(client.services, "replaced")?;
	let Members { state, replaced, carol, dave } = room.members()?;
	let expected = sorted(replaced.iter().map(|(id, _)| id.clone()));
	let joined = join(client, bob, room, &[], &state, Some(&replaced)).await?;

	assert_eq!(joined.status, StatusCode::OK);
	assert_eq!(sorted(joined.asked()), expected, "each replaced event, once");
	assert!(is_joined(client.services, &carol, &joined.room_id).await, "carol was invited");
	assert!(
		is_joined(client.services, &dave, &joined.room_id).await,
		"dave was renamed twice"
	);

	assert!(is_joined(client.services, bob, &joined.room_id).await);

	Ok(())
}

/// A resident that lists the replaced events is asked for none of them.
///
/// It would serve them, so a request for one would not go unnoticed.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_complete_response_fetches_nothing(client: &Client<'_>, bob: &UserId) -> Result {
	let room = room(client.services, "complete")?;
	let Members { state, replaced, carol, dave } = room.members()?;
	let chain = replaced.clone().map(|(_, event)| event);
	let joined = join(client, bob, room, &chain, &state, Some(&replaced)).await?;

	assert_eq!(joined.status, StatusCode::OK);
	assert!(joined.asked().is_empty(), "the response left nothing out");
	assert!(is_joined(client.services, &carol, &joined.room_id).await);
	assert!(is_joined(client.services, &dave, &joined.room_id).await);

	Ok(())
}

/// An event the response listed and this server refused is not fetched instead.
///
/// The response lists carol's invite without a signature. The resident would
/// serve the signed one.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_refused_event_is_not_fetched(client: &Client<'_>, bob: &UserId) -> Result {
	let room = room(client.services, "refused")?;
	let Members { state, replaced, carol, dave } = room.members()?;
	let [(_, invite), (_, first), (_, second)] = replaced.clone();
	let chain = [unsigned(invite), first, second];
	let joined = join(client, bob, room, &chain, &state, Some(&replaced)).await?;

	assert_eq!(joined.status, StatusCode::OK);
	assert!(joined.asked().is_empty(), "a refused event was fetched");
	assert!(
		!is_joined(client.services, &carol, &joined.room_id).await,
		"her invite was refused"
	);

	assert!(is_joined(client.services, &dave, &joined.room_id).await);

	Ok(())
}

fn unsigned(mut event: Value) -> Value {
	event["signatures"] = json!({});
	event
}

/// A fetched event undergoes the same provenance check as the response's own.
///
/// Ghost, a user of this server, created the room. The topic cites a join of
/// ghost that the resident's user sent. It follows only the create event, which
/// the rules allow, so only the provenance check refuses it. The topic is
/// dropped with it.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_forged_fetched_event_is_refused(client: &Client<'_>, bob: &UserId) -> Result {
	let services = client.services;
	let local = services.globals.server_name();
	let id = RoomId::parse(format!("!forged:{local}"))?;
	let room = Room { id, ..room(services, "forged")? };
	let ghost = &UserId::parse_with_server_name("ghost", local)?;
	let mallory = &UserId::parse_with_server_name("mallory", &room.resident)?;
	let create = room.create(ghost)?;
	let joins = json!({ "membership": "join" });
	let join_event = room.member(ghost, ghost, &joins, &[&create.0])?;
	let forged = room.member(mallory, ghost, &joins, &[&create.0])?;
	let rules = room.join_rules(ghost, &[&create.0, &join_event.0])?;
	let topic = json!({ "topic": "forged" });
	let (topic_id, topic) =
		room.event(ghost, "m.room.topic", "", &topic, &[&create.0, &forged.0])?;

	let state = [create.1, join_event.1, rules.1, topic];
	let joined = join(client, bob, room, &[], &state, Some(from_ref(&forged))).await?;

	assert_eq!(joined.status, StatusCode::OK);
	assert_eq!(joined.asked(), from_ref(&forged.0), "the topic waits for it");
	assert!(!services.timeline.pdu_exists(&forged.0).await, "it is refused");
	assert!(!services.timeline.pdu_exists(&topic_id).await, "and the topic with it");

	Ok(())
}

#[implement(Room, params = "<'_>")]
fn member(
	&self,
	sender: &UserId,
	user_id: &UserId,
	content: &Value,
	auth_events: &[&OwnedEventId],
) -> Result<Event> {
	self.event(sender, "m.room.member", user_id.as_str(), content, auth_events)
}

/// A resident that never answers for an event does not stop the join.
///
/// The state cites more events that nobody gives than a join asks for at once.
/// The join waits until its time for fetching is up, then completes without
/// carol, whose invite is one of them.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_silent_resident_does_not_hold_the_join(client: &Client<'_>, bob: &UserId) -> Result {
	let room = room(client.services, "silent")?;
	let owner = &UserId::parse_with_server_name("owner", &room.resident)?;
	let Members { state, carol, .. } = room.members()?;
	let indices = 0..WIDTH;
	let citing = indices.map(|i| {
		let absent = EventId::parse(format!("$absent{i}"))?;
		let topic = room.event(owner, "m.room.topic", &i.to_string(), &json!({}), &[&absent])?;

		Ok(topic.1)
	});

	let state: Vec<_> = state
		.into_iter()
		.map(Ok)
		.chain(citing)
		.collect::<Result<_>>()?;

	let joined = join(client, bob, room, &[], &state, None).await?;

	assert_eq!(joined.status, StatusCode::OK);
	assert_eq!(joined.asked().len(), WIDTH, "the requests that may wait at once");
	assert!(is_joined(client.services, bob, &joined.room_id).await);
	assert!(
		!is_joined(client.services, &carol, &joined.room_id).await,
		"nobody gave the invite"
	);

	Ok(())
}

#[tracing::instrument(level = "debug", skip(services))]
fn room<'a>(services: &'a Services, name: &str) -> Result<Room<'a>> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let resident = server_name(&listener)?;
	let id = RoomId::parse(format!("!{name}:{resident}"))?;
	let key = key_pair("resident")?;

	Ok(Room { services, id, resident, key, listener })
}

#[implement(Room, params = "<'_>")]
fn members(&self) -> Result<Members> {
	let user = |name| UserId::parse_with_server_name(name, &self.resident);
	let (owner, carol, dave) = (user("owner")?, user("carol")?, user("dave")?);
	let create = self.create(&owner)?;
	let joins = json!({ "membership": "join" });
	let owned = self.member(&owner, &owner, &joins, &[&create.0])?;
	let rules = self.join_rules(&owner, &[&create.0, &owned.0])?;
	let invites = json!({ "membership": "invite" });
	let invite = self.member(&owner, &carol, &invites, &[&create.0, &rules.0, &owned.0])?;
	let accepted = self.member(&carol, &carol, &joins, &[&create.0, &rules.0, &invite.0])?;
	let first = self.member(&dave, &dave, &joins, &[&create.0, &rules.0])?;
	let named = |name| json!({ "membership": "join", "displayname": name });
	let second = self.member(&dave, &dave, &named("two"), &[&create.0, &rules.0, &first.0])?;
	let third = self.member(&dave, &dave, &named("three"), &[&create.0, &rules.0, &second.0])?;
	let state = vec![create.1, owned.1, rules.1, accepted.1, third.1];

	Ok(Members {
		state,
		replaced: [invite, first, second],
		carol,
		dave,
	})
}

#[implement(Room, params = "<'_>")]
fn create(&self, creator: &UserId) -> Result<Event> {
	self.event(creator, "m.room.create", "", &json!({ "room_version": "11" }), &[])
}

#[implement(Room, params = "<'_>")]
fn join_rules(&self, sender: &UserId, auth_events: &[&OwnedEventId]) -> Result<Event> {
	let public = json!({ "join_rule": "public" });

	self.event(sender, "m.room.join_rules", "", &public, auth_events)
}

/// Builds a v11 state event, signed by its sender's server.
///
/// It follows the last of its auth events, so a join citing only the create
/// event is the room's first.
#[implement(Room, params = "<'_>")]
fn event(
	&self,
	sender: &UserId,
	kind: &str,
	state_key: &str,
	content: &Value,
	auth_events: &[&OwnedEventId],
) -> Result<Event> {
	let version = RoomVersionId::V11;
	let event = json!({
		"type": kind,
		"state_key": state_key,
		"content": content,
		"room_id": self.id,
		"sender": sender,
		"origin_server_ts": 1,
		"depth": auth_events.len().saturating_add(1),
		"prev_events": auth_events.last().into_iter().collect_vec(),
		"auth_events": auth_events,
	});

	let event = self.signed(sender.server_name(), &version, from_value(event)?)?;
	let event_id = gen_event_id(&event, &version)?;

	Ok((event_id, to_value(event)?))
}

#[implement(Room, params = "<'_>")]
fn signed(
	&self,
	origin: &ServerName,
	version: &RoomVersionId,
	mut event: CanonicalJsonObject,
) -> Result<CanonicalJsonObject> {
	if origin == self.resident {
		let rules = room_version_rules(version)?;

		hash_and_sign_event(origin.as_str(), &self.key, &mut event, &rules.redaction)
			.map_err(|e| err!("sign event as {origin}: {e}"))?;
	} else {
		self.services
			.server_keys
			.hash_and_sign_event(&mut event, version)?;
	}

	Ok(event)
}

/// Serves the room from its resident and joins it as the client's user.
///
/// The resident answers the send_join with the two lists as given. It serves
/// the `events` by ID, or none when it is to stay silent.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		room_id = %room.id,
	),
)]
async fn join(
	client: &Client<'_>,
	user_id: &UserId,
	room: Room<'_>,
	auth_chain: &[Value],
	state: &[Value],
	events: Option<&[Event]>,
) -> Result<Joined> {
	let find = |kind: &str| {
		state
			.iter()
			.find(|event| event["type"] == kind)
			.map(event_id)
			.transpose()
	};

	let create_id = find("m.room.create")?;
	let rules_id = find("m.room.join_rules")?;
	let template = json!({
		"room_version": RoomVersionId::V11,
		"event": {
			"type": "m.room.member",
			"room_id": room.id,
			"sender": user_id,
			"state_key": user_id,
			"content": { "membership": "join" },
			"prev_events": [rules_id],
			"auth_events": [create_id, rules_id],
			"depth": 9,
		},
	});

	let answer = json!({
		"origin": room.resident,
		"auth_chain": auth_chain,
		"state": state,
		"members_omitted": false,
	});

	let resident = Arc::new(Resident {
		events: events.map(|events| events.iter().cloned().collect()),
		asked: Mutex::default(),
	});

	let keys = key_document(&room.resident, &room.key)?;
	let app = Router::new()
		.route("/_matrix/key/v2/server", get(Json(keys)))
		.route("/_matrix/federation/v1/make_join/{*rest}", get(Json(template)))
		.route("/_matrix/federation/v2/send_join/{*rest}", put(Json(answer)))
		.route("/_matrix/federation/v1/event/{event_id}", get(event))
		.with_state(resident.clone());

	let _stub: Stub = serve(client.services, room.listener, app).await?;
	let path = format!("join/{}?via={}", room.id, room.resident);
	let response = client
		.post_url(&client.url(&path), &json!({}))
		.await?;

	Ok(Joined {
		room_id: room.id,
		resident,
		status: response.status(),
	})
}

async fn event(
	State(resident): State<Arc<Resident>>,
	Path(event_id): Path<OwnedEventId>,
) -> Response {
	resident
		.asked
		.lock()
		.expect("locked")
		.push(event_id.clone());

	let Some(events) = &resident.events else {
		return pending().await;
	};

	let Some(event) = events.get(&event_id) else {
		return StatusCode::NOT_FOUND.into_response();
	};

	Json(json!({ "origin": "resident", "origin_server_ts": 1, "pdus": [event] })).into_response()
}

impl Joined {
	fn asked(&self) -> Vec<OwnedEventId> {
		self.resident
			.asked
			.lock()
			.expect("locked")
			.clone()
	}
}

fn sorted<Ids>(ids: Ids) -> Vec<OwnedEventId>
where
	Ids: IntoIterator<Item = OwnedEventId>,
{
	ids.into_iter().sorted_unstable().collect()
}

fn event_id(event: &Value) -> Result<OwnedEventId> {
	gen_event_id(&from_value(event.clone())?, &RoomVersionId::V11)
}

#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
		%room_id,
	),
)]
async fn is_joined(services: &Services, user_id: &UserId, room_id: &RoomId) -> bool {
	services
		.state_cache
		.is_joined(user_id, room_id)
		.await
}
