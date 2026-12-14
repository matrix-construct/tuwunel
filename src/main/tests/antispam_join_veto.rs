//! A receiver setting `check_all_joins` is asked `accept_make_join` about a
//! local user's join and an inbound `make_join`, only to refuse it.
//!
//! Receiver `m`, a Meowlnir brand whose `base_url` is its full prefix, sets the
//! key and lists `user_may_join_room`; `g`, a generic receiver, lists both
//! callbacks without the key, so it is never asked the veto. Each case checks
//! the requests the receivers saw, then the answer. The veto fails closed, and
//! neither a user already joined nor an admin is asked.

#![cfg(test)]

use std::{net::TcpListener, pin::pin, time::Duration};

use futures::future::{Either, select};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result, implement,
	ruma::{
		OwnedUserId, RoomId, UserId,
		api::federation::membership::prepare_join_event::v1::Request as MakeJoinRequest,
	},
};
use tuwunel_service::Services;

use self::{
	answered::answered,
	client::{Client, register},
	federation::send,
	fixture::boot,
	membership::room_path,
	receiver::{Answer, Receivers, serve},
	refused::refused,
};

mod client;
#[expect(dead_code)] // The membership event routes are not driven here.
mod federation;
mod fixture;

#[path = "client/answered.rs"]
mod answered;
#[path = "client/event.rs"]
mod event;
#[expect(dead_code)] // Admitting a user is not driven here.
#[path = "client/membership.rs"]
mod membership;
#[path = "client/put.rs"]
mod put;
#[expect(dead_code)] // Redirects are not driven here.
#[path = "antispam/receiver.rs"]
mod receiver;
#[path = "client/refused.rs"]
mod refused;

const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;

const DENIED: &str = "Not this room";

// How long a message may take while a `make_join` ask is held.
const WAIT: Duration = Duration::from_secs(2);

const ALICE: &str = "antispam-veto-alice-client-access-token";
const BOB: &str = "antispam-veto-bob-client-access-token";
const CAROL: &str = "antispam-veto-carol-client-access-token";
const DAN: &str = "antispam-veto-dan-client-access-token";
const ERIN: &str = "antispam-veto-erin-client-access-token";
const FRANK: &str = "antispam-veto-frank-client-access-token";
const GRACE: &str = "antispam-veto-grace-client-access-token";
const ADMIN: &str = "antispam-veto-admin-client-access-token";

struct Harness<'a> {
	services: &'a Services,
	base: &'a str,
	receivers: &'a Receivers,
	alice: Client<'a>,
	bob: Client<'a>,
	grace: Client<'a>,
	admin: Client<'a>,
	ids: Ids,
}

struct Ids {
	bob: OwnedUserId,
	carol: OwnedUserId,
	dan: OwnedUserId,
	erin: OwnedUserId,
	frank: OwnedUserId,
	grace: OwnedUserId,
	henry: OwnedUserId,
}

#[test]
fn receivers_veto_joins_under_check_all_joins() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let stub = format!("http://{}", listener.local_addr()?);
	let options = [
		format!("antispam.g.base_url=\"{stub}/g\""),
		"antispam.g.authorization=\"g-secret\"".to_owned(),
		"antispam.g.enabled_callbacks=[\"accept_make_join\", \"user_may_join_room\"]".to_owned(),
		"antispam.g.fail_open={ user_may_join_room = true }".to_owned(),
		format!("antispam.m.meowlnir.base_url=\"{stub}/m\""),
		"antispam.m.meowlnir.secret=\"m-secret\"".to_owned(),
		"antispam.m.meowlnir.check_all_joins=true".to_owned(),
		"antispam.m.meowlnir.enabled_callbacks=[\"user_may_join_room\"]".to_owned(),
		"antispam.m.meowlnir.fail_open={ user_may_join_room = true }".to_owned(),
		"admin.room.create=true".to_owned(),
		"registration.grant_admin_to_first_user=false".to_owned(),
		// A refused join is asked again on each attempt; one attempt asks once.
		"rooms.joins.max_attempts_per_request=1".to_owned(),
	];

	boot(
		"antispam_join_veto",
		options.iter().map(String::as_str),
		async |services: &Services, base: &str| exercise(services, base, listener).await,
	)
}

async fn exercise(services: &Services, base: &str, listener: TcpListener) -> Result {
	let (receivers, _stub) = serve(services, listener).await?;

	register(services, "alice", ALICE).await?;

	let bob = register(services, "bob", BOB).await?;
	let carol = register(services, "carol", CAROL).await?;
	let dan = register(services, "dan", DAN).await?;
	let erin = register(services, "erin", ERIN).await?;
	let frank = register(services, "frank", FRANK).await?;
	let grace = register(services, "grace", GRACE).await?;
	let henry = register(services, "henry", "antispam-veto-henry-client-access-token").await?;
	let ids = Ids {
		bob,
		carol,
		dan,
		erin,
		frank,
		grace,
		henry,
	};

	let admin = register(services, "admin", ADMIN).await?;

	// The grant's admin-room join is built directly, never asked.
	services.admin.make_user_admin(&admin).await?;
	receivers.quiet()?;

	let client = |token| Client { services, base, token };
	let h = Harness {
		services,
		base,
		receivers: &receivers,
		alice: client(ALICE),
		bob: client(BOB),
		grace: client(GRACE),
		admin: client(ADMIN),
		ids,
	};

	let room = h
		.alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	receivers.quiet()?;

	h.joins(&room).await?;
	h.refused_joins(&room).await?;
	h.profile(&room).await?;
	h.state_join(&room).await?;
	h.make_joins(&room).await?;
	h.held_make_join(&room).await?;
	h.exemption(&room).await?;

	receivers.quiet()
}

#[implement(Harness, params = "<'_>")]
async fn joins(&self, room: &RoomId) -> Result {
	let Self { bob, ids, .. } = self;
	let response = join(bob, room).await?;

	self.join_asked(&ids.bob, room).await?;
	answered(response, StatusCode::OK).await.map(drop)
}

/// Checks the user's join asked `user_may_join_room`, then `m` the veto, and
/// no one else anything.
///
/// The veto body names the joining user and the room, and it comes after both
/// receivers answered the first callback.
#[implement(Harness, params = "<'_>")]
async fn join_asked(&self, user: &UserId, room: &RoomId) -> Result {
	let [g, m] = self.asked_to_join(user, room).await?;
	let (veto, body) = self.asked_at("m", "accept_make_join").await?;

	assert_eq!(body, json!({ "user": user, "room": room }));
	assert!([g, m, veto].is_sorted(), "the veto is asked last");
	self.receivers.quiet()
}

/// Checks `g` and `m` were asked `user_may_join_room` about the user's join,
/// each with the user, the room and no invite.
///
/// It returns the two requests' places among every receiver's requests, so a
/// caller can check their order against the veto's.
#[implement(Harness, params = "<'_>")]
async fn asked_to_join(&self, user: &UserId, room: &RoomId) -> Result<[usize; 2]> {
	let joined = json!({ "user": user, "room": room, "is_invited": false });
	let (g, g_body) = self.asked_at("g", "user_may_join_room").await?;
	let (m, m_body) = self.asked_at("m", "user_may_join_room").await?;

	assert_eq!((g_body, m_body), (joined.clone(), joined));

	Ok([g, m])
}

/// Checks the receiver's next request and returns its place among every
/// receiver's requests, with its body.
///
/// Its method, path, bearer secret and content type must be the receiver's,
/// and its body must hold exactly the callback's keys.
#[implement(Harness, params = "<'_>")]
async fn asked_at(&self, receiver: &str, callback: &str) -> Result<(usize, Value)> {
	let asked = self.receivers.next(receiver).await?;
	let keys: &[&str] = match callback {
		| "user_may_join_room" => &["is_invited", "room", "user"],
		| _ => &["room", "user"],
	};

	let written: Vec<_> = asked
		.body
		.as_object()
		.into_iter()
		.flat_map(|body| body.keys().map(String::as_str))
		.collect();

	let bearer = format!("Bearer {receiver}-secret");

	assert_eq!(asked.method, Method::POST, "{}", asked.path);
	assert_eq!(asked.path, format!("/{receiver}/{callback}"));
	assert_eq!(asked.authorization.as_deref(), Some(bearer.as_str()), "{}", asked.path);
	assert_eq!(asked.content_type.as_deref(), Some("application/json"), "{}", asked.path);
	assert_eq!(written, keys, "{}: {}", asked.path, asked.body);

	Ok((asked.arrival, asked.body))
}

/// The veto's deny refuses a join with its text, and a fault, Meowlnir's 404
/// for a room it does not protect included, refuses it with `M_UNKNOWN`.
///
/// A join `user_may_join_room` refuses is never asked the veto.
#[implement(Harness, params = "<'_>")]
async fn refused_joins(&self, room: &RoomId) -> Result {
	let Self { services, base, receivers, ids, .. } = self;
	let not_found = json!({ "errcode": "M_NOT_FOUND", "error": "Unknown room" });
	let failed = Answer::Json(StatusCode::INTERNAL_SERVER_ERROR, json!({}));
	let cases = [
		(CAROL, &ids.carol, deny(DENIED), "M_FORBIDDEN"),
		(ERIN, &ids.erin, failed, "M_UNKNOWN"),
		(FRANK, &ids.frank, Answer::Json(StatusCode::NOT_FOUND, not_found), "M_UNKNOWN"),
	];

	for (token, user, veto, errcode) in cases {
		let client = Client { services, base, token };

		receivers.script("m", allow());
		receivers.script("m", veto);

		let response = join(&client, room).await?;

		self.join_asked(user, room).await?;

		let body = refused(response, FORBIDDEN, errcode).await?;

		self.not_joined(user, room).await?;
		let denied = body["error"] == format!("M_FORBIDDEN: {DENIED}");

		assert_eq!(denied, errcode == "M_FORBIDDEN", "{body}");
	}

	let dan = Client { services, base, token: DAN };

	receivers.script("m", deny(DENIED));

	let response = join(&dan, room).await?;

	self.asked_only_to_join(&ids.dan, room).await?;
	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	self.not_joined(&ids.dan, room).await
}

/// Checks the user's join asked `user_may_join_room` and nothing else, the
/// veto included.
#[implement(Harness, params = "<'_>")]
async fn asked_only_to_join(&self, user: &UserId, room: &RoomId) -> Result {
	self.asked_to_join(user, room).await?;
	self.receivers.quiet()
}

#[implement(Harness, params = "<'_>")]
async fn not_joined(&self, user: &UserId, room: &RoomId) -> Result {
	if self
		.services
		.state_cache
		.is_joined(user, room)
		.await
	{
		return Err!("{user} joined though refused");
	}

	Ok(())
}

/// A joined user's own member event, here a new display name, asks
/// `user_may_join_room` but never the veto.
///
/// A display name change is a join over a join, which a receiver failing
/// closed must not refuse.
#[implement(Harness, params = "<'_>")]
async fn profile(&self, room: &RoomId) -> Result {
	let Self { bob, ids, .. } = self;
	let profile = json!({ "membership": "join", "displayname": "Bob" });
	let response = put_member(bob, room, &ids.bob, &profile).await?;

	self.asked_only_to_join(&ids.bob, room).await?;
	answered(response, StatusCode::OK).await.map(drop)
}

/// A self-join through `PUT /state` asks the veto as a join does, and its
/// deny refuses it.
///
/// Grace is not a member, so her member event is a join, not a profile write.
#[implement(Harness, params = "<'_>")]
async fn state_join(&self, room: &RoomId) -> Result {
	let Self { receivers, grace, ids, .. } = self;

	receivers.script("m", allow());
	receivers.script("m", deny(DENIED));

	let joined = json!({ "membership": "join" });
	let response = put_member(grace, room, &ids.grace, &joined).await?;

	self.join_asked(&ids.grace, room).await?;
	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	self.not_joined(&ids.grace, room).await
}

/// An inbound `make_join` asks `m` the veto alone, about the user named.
///
/// A deny answers the origin 403; a fault answers
/// `M_UNABLE_TO_AUTHORISE_JOIN`, on which the joining server tries another
/// server; an allow gives the template.
#[implement(Harness, params = "<'_>")]
async fn make_joins(&self, room: &RoomId) -> Result {
	let Self { receivers, ids, .. } = self;
	let failed = Answer::Json(StatusCode::INTERNAL_SERVER_ERROR, json!({}));
	let cases = [
		(Some(deny(DENIED)), 403, "M_FORBIDDEN"),
		(Some(failed), 400, "M_UNABLE_TO_AUTHORISE_JOIN"),
		(None, 200, "room_version"),
	];

	for (veto, status, expected) in cases {
		if let Some(veto) = veto {
			receivers.script("m", veto);
		}

		let (answered, body) = self.make_join(room, &ids.henry).await?;
		let (_, asked) = self.asked_at("m", "accept_make_join").await?;

		assert_eq!(asked, json!({ "user": ids.henry, "room": room }));
		assert_eq!(answered, status, "{body}");
		assert!(body.contains(expected), "{body}");
		receivers.quiet()?;
	}

	Ok(())
}

/// Sends a `make_join` for the user, signed as this server, whose user it is.
///
/// The request offers the room's own version, so only the veto can refuse it.
#[implement(Harness, params = "<'_>")]
async fn make_join(&self, room: &RoomId, user: &UserId) -> Result<(u16, String)> {
	let Self { services, base, .. } = self;
	let version = services.state.get_room_version(room).await?;
	let request = MakeJoinRequest {
		room_id: room.to_owned(),
		user_id: user.to_owned(),
		ver: vec![version],
	};

	send(services, base, request).await
}

/// The `make_join` ask holds no lock on the room: a message is sent while the
/// receiver delays its answer.
///
/// The receiver holds the ask until the message is sent or `WAIT` ends.
#[implement(Harness, params = "<'_>")]
async fn held_make_join(&self, room: &RoomId) -> Result {
	let Self { receivers, alice, ids, .. } = self;

	receivers.script("m", Answer::Park);

	let make_join = pin!(self.make_join(room, &ids.henry));
	let make_join = match select(make_join, pin!(receivers.arrived.notified())).await {
		| Either::Left((made, _)) => return Err!("the make_join was not held: {made:?}"),
		| Either::Right(((), make_join)) => make_join,
	};

	let send = pin!(alice.send_text(room, "held", "meanwhile"));
	let deadline = pin!(sleep(WAIT));
	let sent = select(send, deadline).await;

	receivers.release.notify_one();

	// Both are awaited before either is judged, so no request outlives the
	// exercise.
	let made = make_join.await;
	let sent = match sent {
		| Either::Left((sent, _)) => sent.map(drop),
		| Either::Right(((), send)) => send
			.await
			.and_then(|_| Err!("the message waited on the held make_join")),
	};

	let (status, body) = made?;

	sent?;
	assert_eq!(status, 200, "{body}");
	self.asked_at("m", "accept_make_join").await?;
	receivers.quiet()
}

/// An admin's join is asked about by no receiver.
///
/// Admins are exempt from both callbacks, so a receiver that is down never
/// keeps the operator out of a room.
#[implement(Harness, params = "<'_>")]
async fn exemption(&self, room: &RoomId) -> Result {
	self.admin.act(room, "join").await?;
	self.receivers.quiet()
}

async fn join(client: &Client<'_>, room: &RoomId) -> Result<Response> {
	let url = client.url(&room_path(room, "join"));

	client.post_url(&url, &json!({})).await
}

async fn put_member(
	client: &Client<'_>,
	room: &RoomId,
	user: &UserId,
	content: &Value,
) -> Result<Response> {
	let member = format!("state/m.room.member/{user}");
	let url = client.url(&room_path(room, &member));

	client.request(Method::PUT, &url, content).await
}

fn allow() -> Answer { Answer::Json(StatusCode::OK, json!({})) }

fn deny(text: &str) -> Answer {
	Answer::Json(FORBIDDEN, json!({ "errcode": "M_FORBIDDEN", "error": text }))
}
