//! Antispam receivers are asked before invites, joins, messages and state
//! events.
//!
//! One boot with five receivers on one stub: `a` enables the three invite and
//! join callbacks, `b` only `user_may_invite`, `m` is a Meowlnir brand table
//! with its default callbacks behind a proxy prefix, `e` enables only
//! `check_event_for_spam`, and `c` enables only `check_login_for_spam`, so it
//! must receive no requests. Each case asserts
//! the requests the receivers saw, then what the client or the origin server
//! was answered,
//! since a join fails open and an allowed invite looks the same whether or not
//! anyone was asked.

#![cfg(test)]

use std::{net::TcpListener, pin::pin, time::Duration};

use futures::future::{Either, select};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result, implement,
	ruma::{
		EventId, OwnedUserId, RoomId, UserId,
		api::federation::membership::{
			RawStrippedState, create_invite::v2::Request as InviteRequest,
		},
		events::{
			StateEventType,
			room::member::{MembershipState, RoomMemberEventContent},
		},
	},
	utils::result::NotFound,
};
use tuwunel_matrix::{Event, pdu::PduBuilder};
use tuwunel_service::Services;

use self::{
	answered::answered,
	client::{Client, accepted, field, register},
	federation::send,
	fixture::boot,
	membership::room_path,
	receiver::{Answer, Receivers, serve},
	refused::refused,
	sign_pdu::sign_pdu,
};

mod client;
#[expect(dead_code)] // Membership routes are not driven here.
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
#[path = "antispam/receiver.rs"]
mod receiver;
#[path = "client/redact.rs"]
mod redact;
#[path = "client/refused.rs"]
mod refused;
#[path = "fixture/sign.rs"]
mod sign;
#[path = "fixture/sign_pdu.rs"]
mod sign_pdu;
#[path = "client/state.rs"]
mod state;

const MANAGEMENT_ROOM: &str = "!management:example.com";

const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;

const DENIED: &str = "No invites from you";

/// Schedules an event far enough ahead that only an explicit send fires it.
const DELAY: &str = "org.matrix.msc4140.delay=600000";

/// How long a message may take while a join's ask is held.
const WAIT: Duration = Duration::from_secs(2);

const ALICE: &str = "antispam-alice-client-access-token";
const BOB: &str = "antispam-bob-client-access-token";
const CAROL: &str = "antispam-carol-client-access-token";
const DAN: &str = "antispam-dan-client-access-token";
const ADMIN: &str = "antispam-admin-client-access-token";

struct Harness<'a> {
	services: &'a Services,
	base: &'a str,
	receivers: &'a Receivers,
	alice: Client<'a>,
	bob: Client<'a>,
	carol: Client<'a>,
	dan: Client<'a>,
	admin: Client<'a>,
	ids: Ids,
}

struct Ids {
	alice: OwnedUserId,
	bob: OwnedUserId,
	carol: OwnedUserId,
	dan: OwnedUserId,
	erin: OwnedUserId,
	frank: OwnedUserId,
	admin: OwnedUserId,
}

#[test]
fn receivers_are_asked_before_invites_and_joins() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let stub = format!("http://{}", listener.local_addr()?);
	let options = options(&stub);

	boot(
		"antispam",
		options.iter().map(String::as_str),
		async |services: &Services, base: &str| exercise(services, base, listener).await,
	)
}

fn options(stub: &str) -> [String; 17] {
	[
		format!("antispam.a.base_url=\"{stub}/a\""),
		"antispam.a.authorization=\"a-secret\"".to_owned(),
		"antispam.a.enabled_callbacks=[\"user_may_invite\", \"user_may_join_room\", \
		 \"federated_user_may_invite\"]"
			.to_owned(),
		format!("antispam.b.base_url=\"{stub}/b\""),
		"antispam.b.authorization=\"b-secret\"".to_owned(),
		"antispam.b.enabled_callbacks=[\"user_may_invite\"]".to_owned(),
		format!("antispam.m.meowlnir.base_url=\"{stub}/m\""),
		format!("antispam.m.meowlnir.management_room=\"{MANAGEMENT_ROOM}\""),
		"antispam.m.meowlnir.secret=\"m-secret\"".to_owned(),
		format!("antispam.c.base_url=\"{stub}/c\""),
		"antispam.c.authorization=\"c-secret\"".to_owned(),
		"antispam.c.enabled_callbacks=[\"check_login_for_spam\"]".to_owned(),
		format!("antispam.e.base_url=\"{stub}/e\""),
		"antispam.e.authorization=\"e-secret\"".to_owned(),
		"antispam.e.enabled_callbacks=[\"check_event_for_spam\"]".to_owned(),
		"admin.room.create=true".to_owned(),
		"registration.grant_admin_to_first_user=false".to_owned(),
	]
}

async fn exercise(services: &Services, base: &str, listener: TcpListener) -> Result {
	let (receivers, _stub) = serve(services, listener).await?;
	let alice = register(services, "alice", ALICE).await?;
	let bob = register(services, "bob", BOB).await?;
	let carol = register(services, "carol", CAROL).await?;
	let dan = register(services, "dan", DAN).await?;
	let erin = register(services, "erin", "antispam-erin-client-access-token").await?;
	let frank = register(services, "frank", "antispam-frank-client-access-token").await?;
	let admin = register(services, "admin", ADMIN).await?;
	let ids = Ids {
		alice,
		bob,
		carol,
		dan,
		erin,
		frank,
		admin,
	};

	// The grant's admin-room invite and join are built directly, never asked.
	services.admin.make_user_admin(&ids.admin).await?;
	receivers.quiet()?;

	let client = |token| Client { services, base, token };
	let h = Harness {
		services,
		base,
		receivers: &receivers,
		alice: client(ALICE),
		bob: client(BOB),
		carol: client(CAROL),
		dan: client(DAN),
		admin: client(ADMIN),
		ids,
	};

	let public = json!({ "preset": "public_chat" });
	let room = h.alice.create_room(&public).await?;
	let lobby = h.alice.create_room(&public).await?;

	receivers.quiet()?;

	h.invites(&room).await?;
	h.joins(&lobby).await?;
	h.exemption(&lobby).await?;
	h.inbound(&room).await?;
	h.lock_scope(&lobby).await?;
	h.events(&lobby).await?;
	h.state_events(&lobby).await?;

	receivers.quiet()
}

/// Local invites ask `a` then `b`, and a refusal reaches the inviter.
///
/// A deny carries the receiver's text; a fault and a redirect, which the
/// server never follows, refuse with `M_UNKNOWN`, as invites fail closed. A
/// remote invitee, a `PUT /state` invite and a delayed one are each asked.
#[implement(Harness, params = "<'_>")]
async fn invites(&self, room: &RoomId) -> Result {
	let Self { receivers, ids, .. } = self;
	let response = self.invite(room, &ids.bob).await?;
	let body = self.asked("a", "user_may_invite").await?;

	assert_eq!(body, json!({ "inviter": ids.alice, "invitee": ids.bob, "room_id": room }));
	self.asked("b", "user_may_invite").await?;
	receivers.quiet()?;
	answered(response, StatusCode::OK).await?;

	receivers.script("a", deny(DENIED));

	let text = self
		.refused_invite(room, &ids.carol, "M_FORBIDDEN")
		.await?;

	assert_eq!(text, format!("M_FORBIDDEN: {DENIED}"));

	receivers.script("a", Answer::Json(StatusCode::INTERNAL_SERVER_ERROR, json!({})));

	let text = self
		.refused_invite(room, &ids.carol, "M_UNKNOWN")
		.await?;

	assert_eq!(text, "M_UNKNOWN: The server's antispam service is unavailable.");

	// The redirect's target would allow, so following it would admit the invite.
	receivers.script("a", Answer::Redirect("/a/allow"));
	self.refused_invite(room, &ids.carol, "M_UNKNOWN")
		.await?;

	let remote = UserId::parse("@dave:remote.invalid")?;

	receivers.script("a", deny(DENIED));
	self.refused_invite(room, &remote, "M_FORBIDDEN")
		.await?;

	let member = format!("state/m.room.member/{}", ids.carol);

	self.refused_state_invite(room, &member).await?;

	// A delayed invite is asked when it is scheduled.
	let delayed = format!("{member}?org.matrix.msc4140.delay=60000");

	self.refused_state_invite(room, &delayed).await?;
	self.refused_invite_at_creation().await
}

#[implement(Harness, params = "<'_>")]
async fn invite(&self, room: &RoomId, invitee: &UserId) -> Result<Response> {
	let Self { alice, .. } = self;
	let url = alice.url(&room_path(room, "invite"));

	alice
		.post_url(&url, &json!({ "user_id": invitee }))
		.await
}

/// Pops the receiver's next request and checks it.
///
/// Its method, path, bearer secret and content type must be the receiver's,
/// and its body must hold exactly the callback's keys.
#[implement(Harness, params = "<'_>")]
async fn asked(&self, receiver: &str, callback: &str) -> Result<Value> {
	let (_, body) = self.asked_at(receiver, callback).await?;

	Ok(body)
}

/// Checks the receiver's next request as `asked` does.
///
/// It also returns the request's place among every receiver's requests, so a
/// case can check their order across receivers.
#[implement(Harness, params = "<'_>")]
async fn asked_at(&self, receiver: &str, callback: &str) -> Result<(usize, Value)> {
	let asked = self.receivers.next(receiver).await?;
	let prefix = match receiver {
		| "m" => format!("/m/_meowlnir/antispam/{MANAGEMENT_ROOM}"),
		| _ => format!("/{receiver}"),
	};

	let keys: &[&str] = match callback {
		| "user_may_invite" => &["invitee", "inviter", "room_id"],
		| "user_may_join_room" => &["is_invited", "room", "user"],
		| _ => &["event"],
	};

	let written: Vec<_> = asked
		.body
		.as_object()
		.into_iter()
		.flat_map(|body| body.keys().map(String::as_str))
		.collect();

	let bearer = format!("Bearer {receiver}-secret");

	assert_eq!(asked.method, Method::POST, "{}", asked.path);
	assert_eq!(asked.path, format!("{prefix}/{callback}"));
	assert_eq!(asked.authorization.as_deref(), Some(bearer.as_str()), "{}", asked.path);
	assert_eq!(asked.content_type.as_deref(), Some("application/json"), "{}", asked.path);
	assert_eq!(written, keys, "{}: {}", asked.path, asked.body);

	Ok((asked.arrival, asked.body))
}

/// Sends Alice's invite and checks `a` alone refused it.
///
/// The refusal's text comes back for the case to judge.
#[implement(Harness, params = "<'_>")]
async fn refused_invite(&self, room: &RoomId, invitee: &UserId, errcode: &str) -> Result<String> {
	let response = self.invite(room, invitee).await?;

	self.refused_at_a(response, invitee, errcode)
		.await
}

/// Checks a refused invite and returns the refusal's text.
///
/// The requests are checked before the response, so a seat that asked no one
/// fails there rather than on the status.
#[implement(Harness, params = "<'_>")]
async fn refused_at_a(
	&self,
	response: Response,
	invitee: &UserId,
	errcode: &str,
) -> Result<String> {
	self.stopped_at_a(invitee).await?;

	let body = refused(response, FORBIDDEN, errcode).await?;
	let text = text(&body).to_owned();

	Ok(text)
}

/// Checks `a` alone was asked about Alice's invite of the user.
///
/// A refusal by `a` ends the walk, so `b` is never asked.
#[implement(Harness, params = "<'_>")]
async fn stopped_at_a(&self, invitee: &UserId) -> Result {
	self.invited("a", invitee).await?;
	self.receivers.quiet()
}

#[implement(Harness, params = "<'_>")]
async fn invited(&self, receiver: &str, invitee: &UserId) -> Result {
	let body = self.asked(receiver, "user_may_invite").await?;

	assert_eq!(body["inviter"], json!(self.ids.alice), "{body}");
	assert_eq!(body["invitee"], json!(invitee), "{body}");

	Ok(())
}

/// Sends Carol's invite as a member event, which `a` denies.
#[implement(Harness, params = "<'_>")]
async fn refused_state_invite(&self, room: &RoomId, endpoint: &str) -> Result {
	let Self { receivers, alice, ids, .. } = self;
	let url = alice.url(&room_path(room, endpoint));

	receivers.script("a", deny(DENIED));

	let invite = json!({ "membership": "invite" });
	let response = alice.request(Method::PUT, &url, &invite).await?;

	self.refused_at_a(response, &ids.carol, "M_FORBIDDEN")
		.await
		.map(drop)
}

/// A room created with a refused invite is still created, without it.
///
/// createRoom logs and drops an invite that fails, as it does any other.
#[implement(Harness, params = "<'_>")]
async fn refused_invite_at_creation(&self) -> Result {
	let Self { services, receivers, alice, ids, .. } = self;

	receivers.script("a", deny(DENIED));

	let created = json!({ "preset": "public_chat", "invite": [ids.frank] });
	let response = alice
		.post_url(&alice.url("createRoom"), &created)
		.await?;

	self.stopped_at_a(&ids.frank).await?;

	let created = accepted(response).await?;
	let room = RoomId::parse(field(&created, "room_id")?)?;
	let invited = services
		.state_cache
		.is_invited(&ids.frank, &room)
		.await;

	assert!(!invited, "the refused invite was sent");

	Ok(())
}

/// Joins ask `a` then `m`, and a receiver's fault admits them.
///
/// Joins fail open, so the walk goes on past `a`'s fault to `m`. A member
/// event for oneself that only changes a display name is asked as a join.
#[implement(Harness, params = "<'_>")]
async fn joins(&self, lobby: &RoomId) -> Result {
	let Self { receivers, bob, carol, ids, .. } = self;

	self.join_asked(bob, &ids.bob, lobby).await?;

	receivers.script("a", Answer::Json(StatusCode::INTERNAL_SERVER_ERROR, json!({})));
	self.join_asked(carol, &ids.carol, lobby).await?;

	let member = format!("state/m.room.member/{}", ids.bob);
	let profile = json!({ "membership": "join", "displayname": "Bob" });
	let response = bob
		.request(Method::PUT, &bob.url(&room_path(lobby, &member)), &profile)
		.await?;

	self.joined(&ids.bob, lobby).await?;
	answered(response, StatusCode::OK).await.map(drop)
}

/// Joins the room as the client's user and checks the join was asked.
#[implement(Harness, params = "<'_>")]
async fn join_asked(&self, client: &Client<'_>, user: &UserId, room: &RoomId) -> Result {
	let response = join(client, room).await?;

	self.joined(user, room).await?;
	answered(response, StatusCode::OK).await.map(drop)
}

/// Checks `a` then `m` were asked about the user's join, and no one else.
///
/// The order is checked across the two receivers, not only within each.
#[implement(Harness, params = "<'_>")]
async fn joined(&self, user: &UserId, room: &RoomId) -> Result {
	let joined = json!({ "user": user, "room": room, "is_invited": false });
	let (a, a_body) = self.asked_at("a", "user_may_join_room").await?;
	let (m, m_body) = self.asked_at("m", "user_may_join_room").await?;

	assert_eq!((a_body, m_body), (joined.clone(), joined));
	assert!(a < m, "a receiver is asked in the order of the receivers' IDs");
	self.receivers.quiet()
}

/// An admin's invites and joins are not asked about.
///
/// A non-admin's invite right after is, so the receivers were reachable.
#[implement(Harness, params = "<'_>")]
async fn exemption(&self, lobby: &RoomId) -> Result {
	let Self { receivers, admin, ids, .. } = self;
	let own = admin
		.create_room(&json!({ "preset": "private_chat" }))
		.await?;

	admin.act_on(&own, "invite", &ids.carol).await?;
	admin.act(lobby, "join").await?;
	receivers.quiet()?;

	let response = self.invite(lobby, &ids.frank).await?;

	self.invited("a", &ids.frank).await?;
	self.invited("b", &ids.frank).await?;
	receivers.quiet()?;
	answered(response, StatusCode::OK).await.map(drop)
}

/// An inbound invite asks `federated_user_may_invite` of `a` and `m`, then
/// `user_may_invite` of `a` and `b`; a federated deny ends it there.
///
/// The federated body carries the signed event's ID and the room's create
/// event in its stripped state, whose sender Meowlnir checks.
#[implement(Harness, params = "<'_>")]
async fn inbound(&self, room: &RoomId) -> Result {
	let Self { receivers, ids, .. } = self;
	let (status, event_id) = self.deliver_invite(room, &ids.erin).await?;
	let (a_federated, body) = self
		.asked_at("a", "federated_user_may_invite")
		.await?;

	let event = &body["event"];
	let creator = event["unsigned"]["invite_room_state"]
		.as_array()
		.into_iter()
		.flatten()
		.find(|state| state["type"] == "m.room.create")
		.map(|create| &create["sender"]);

	assert_eq!(event["event_id"], json!(event_id), "{body}");
	assert_eq!(event["state_key"], json!(ids.erin), "{body}");
	assert_eq!(creator, Some(&json!(ids.alice)), "{body}");

	let invited = json!({ "inviter": ids.alice, "invitee": ids.erin, "room_id": room });
	let (m_federated, m_body) = self
		.asked_at("m", "federated_user_may_invite")
		.await?;

	let (a_invite, a_body) = self.asked_at("a", "user_may_invite").await?;
	let (b_invite, b_body) = self.asked_at("b", "user_may_invite").await?;

	assert_eq!(m_body, body);
	assert_eq!((a_body, b_body), (invited.clone(), invited));
	assert!(
		[a_federated, m_federated, a_invite, b_invite].is_sorted(),
		"every receiver is asked the federated callback before any is asked the other"
	);

	receivers.quiet()?;
	assert_eq!(status, 200);

	// A deny by the last receiver asked the federated callback still ends it.
	self.denied_inbound(room, "m", &["a", "m"])
		.await?;

	self.denied_inbound(room, "a", &["a"]).await
}

/// Delivers an invite from Alice over the federation route.
///
/// Its stripped state is the room's create event. The status and the signed
/// event's ID come back.
#[implement(Harness, params = "<'_>")]
async fn deliver_invite(&self, room: &RoomId, invitee: &UserId) -> Result<(u16, String)> {
	let Self { services, base, ids, .. } = self;
	let content = RoomMemberEventContent::new(MembershipState::Invite);
	let builder = PduBuilder::state(invitee.to_string(), &content);
	let (event_id, event) = sign_pdu(services, &ids.alice, room, builder).await?;
	let create = services
		.state_accessor
		.room_state_get(room, &StateEventType::RoomCreate, "")
		.await?;

	let create = services
		.timeline
		.get_pdu_json(&create.event_id)
		.await?;

	let create = services
		.federation
		.format_pdu_into(create, None)
		.await;

	let room_version = services.state.get_room_version(room).await?;
	let request = InviteRequest {
		room_id: room.to_owned(),
		event_id: event_id.clone(),
		room_version,
		event,
		invite_room_state: vec![RawStrippedState::Pdu(create)],
		via: None,
	};

	let (status, _) = send(services, base, request).await?;

	Ok((status, event_id.to_string()))
}

/// Delivers an inbound invite the receiver denies in the federated pass.
///
/// Only the receivers named are asked, all of them the federated callback, and
/// the origin is answered 403.
#[implement(Harness, params = "<'_>")]
async fn denied_inbound(&self, room: &RoomId, denier: &str, asked: &[&str]) -> Result {
	let Self { receivers, ids, .. } = self;

	receivers.script(denier, deny(DENIED));

	let (status, _) = self.deliver_invite(room, &ids.erin).await?;

	for receiver in asked {
		self.asked(receiver, "federated_user_may_invite")
			.await?;
	}

	receivers.quiet()?;
	assert_eq!(status, 403);

	Ok(())
}

/// No seat holds the room's state lock while its receiver answers.
///
/// A message in the room is sent while a join's ask is held.
#[implement(Harness, params = "<'_>")]
async fn lock_scope(&self, lobby: &RoomId) -> Result {
	let Self { receivers, alice, dan, ids, .. } = self;

	receivers.script("a", Answer::Park);

	let join = pin!(dan.act(lobby, "join"));
	let join = match select(join, pin!(receivers.arrived.notified())).await {
		| Either::Left((joined, _)) => return Err!("the join was not held: {joined:?}"),
		| Either::Right(((), join)) => join,
	};

	let send = pin!(alice.send_text(lobby, "held", "meanwhile"));
	let deadline = pin!(sleep(WAIT));
	let sent = select(send, deadline).await;

	receivers.release.notify_one();

	// Both are awaited before either is judged, so no request outlives the
	// exercise.
	let joined = join.await;
	let sent = match sent {
		| Either::Left((sent, _)) => sent.map(drop),
		| Either::Right(((), send)) => send
			.await
			.and_then(|_| Err!("the message waited on the held join")),
	};

	joined.and(sent)?;
	assert_eq!(self.asked("a", "user_may_join_room").await?["user"], json!(ids.dan));
	self.asked("m", "user_may_join_room").await?;
	self.asked("e", "check_event_for_spam").await?;
	receivers.quiet()
}

/// A message asks `e` alone, about the event it stores.
///
/// A deny refuses the message with the receiver's text and stores nothing,
/// and an admin's message is never asked about.
#[implement(Harness, params = "<'_>")]
async fn events(&self, lobby: &RoomId) -> Result {
	let Self { services, receivers, alice, admin, .. } = self;
	let sent = alice.send_text(lobby, "checked", "hello").await?;
	let body = self.asked("e", "check_event_for_spam").await?;

	assert_eq!(body["event"]["event_id"], json!(sent));
	assert_eq!(body["event"]["unsigned"], json!({}));
	receivers.quiet()?;

	receivers.script("e", deny("Spam."));

	let path = format!("rooms/{lobby}/send/m.room.message/denied");
	let message = json!({ "msgtype": "m.text", "body": "spam" });
	let response = alice
		.request(Method::PUT, &alice.url(&path), &message)
		.await?;

	let body = self.asked("e", "check_event_for_spam").await?;
	let refusal = refused(response, FORBIDDEN, "M_FORBIDDEN").await?;
	let denied = EventId::parse(
		body["event"]["event_id"]
			.as_str()
			.unwrap_or_default(),
	)?;

	let stored = services.timeline.get_pdu_id(&denied).await;

	assert_eq!(text(&refusal), "M_FORBIDDEN: Spam.");
	assert!(stored.is_missing(), "the refused message is not stored");
	receivers.quiet()?;

	admin.send_text(lobby, "exempt", "admin").await?;
	receivers.quiet()
}

/// A state event and a delayed send ask `e` under the room's lock.
///
/// A deny refuses a delayed send and finalises it. Membership, power events
/// and redactions by every route are never asked about, nor are the events
/// room creation builds or an admin's delayed send.
/// A member event rejoining asks only the join callback.
#[implement(Harness, params = "<'_>")]
async fn state_events(&self, lobby: &RoomId) -> Result {
	let Self { receivers, alice, admin, ids, .. } = self;
	let named = json!({ "preset": "public_chat", "name": "Named", "topic": "Topical" });

	alice.create_room(&named).await?;
	receivers.quiet()?;

	let topic = json!({ "topic": "asked" });
	let topic = alice
		.put_state(lobby, "m.room.topic", "", &topic)
		.await?;

	let body = self.asked("e", "check_event_for_spam").await?;

	assert_eq!(body["event"]["event_id"], json!(topic));
	receivers.quiet()?;

	let member = json!({ "membership": "join", "displayname": "Alice" });
	let powers = json!({ "users_default": 0, "state_default": 60 });
	let rules = json!({ "join_rule": "invite" });

	alice
		.put_state(lobby, "m.room.member", ids.alice.as_str(), &member)
		.await?;

	self.joined(&ids.alice, lobby).await?;

	let rules = alice
		.put_state(lobby, "m.room.join_rules", "", &rules)
		.await?;

	let powers = alice
		.put_state(lobby, "m.room.power_levels", "", &powers)
		.await?;

	let invite = json!("invite");

	self.stored(&rules, "join_rule", invite).await?;
	self.stored(&powers, "state_default", json!(60))
		.await?;

	let path = format!("rooms/{lobby}/send/m.room.redaction/redacted");
	let redaction = json!({ "redacts": topic });

	alice.put_event(&path, &redaction).await?;

	alice.redact(lobby, &topic, "redact").await?;
	receivers.quiet()?;

	let message = json!({ "msgtype": "m.text", "body": "later" });
	let delayed = schedule(alice, lobby, "m.room.message", "later", &message).await?;

	receivers.quiet()?;
	send_now(alice, &delayed).await?;

	let body = self.asked("e", "check_event_for_spam").await?;

	assert_eq!(body["event"]["content"]["body"], json!("later"));
	receivers.quiet()?;
	receivers.script("e", deny("Spam."));

	let spam = json!({ "msgtype": "m.text", "body": "spam" });
	let delayed = schedule(alice, lobby, "m.room.message", "spam", &spam).await?;
	let response = send_action(alice, &delayed).await?;

	self.asked("e", "check_event_for_spam").await?;
	refused(response, FORBIDDEN, "M_FORBIDDEN").await?;

	// A refused send is finalised, so sending it again conflicts.
	let again = send_action(alice, &delayed).await?;

	refused(again, StatusCode::CONFLICT, "M_UNKNOWN").await?;
	receivers.quiet()?;

	let delayed = schedule(alice, lobby, "m.room.redaction", "redaction", &redaction).await?;

	send_now(alice, &delayed).await?;

	let delayed = schedule(admin, lobby, "m.room.message", "admin", &message).await?;

	send_now(admin, &delayed).await?;
	receivers.quiet()
}

/// Checks that a state write stored a new event with the content sent, so
/// it reached the event check rather than answering the room's current one.
#[implement(Harness, params = "<'_>")]
async fn stored(&self, event_id: &EventId, key: &str, value: Value) -> Result {
	let pdu = self.services.timeline.get_pdu(event_id).await?;

	assert_eq!(pdu.get_content_as_value()[key], value, "{event_id}");

	Ok(())
}

/// Schedules an event far ahead and returns its delay ID.
///
/// The delay is ten minutes, so only an explicit send fires the event.
async fn schedule(
	client: &Client<'_>,
	room: &RoomId,
	event_type: &str,
	txn_id: &str,
	content: &Value,
) -> Result<String> {
	let path = format!("rooms/{room}/send/{event_type}/{txn_id}?{DELAY}");
	let reply = client.put(&path, content).await?;

	field(&reply, "delay_id").map(ToOwned::to_owned)
}

/// Sends a scheduled event now.
///
/// The send action answers once the event is stored or refused, so the
/// receivers' requests about it have arrived when this returns.
async fn send_now(client: &Client<'_>, delay_id: &str) -> Result {
	accepted(send_action(client, delay_id).await?)
		.await
		.map(drop)
}

/// Asks the server to send a scheduled event now, for the caller to judge
/// the answer.
async fn send_action(client: &Client<'_>, delay_id: &str) -> Result<Response> {
	let action = format!("delayed_events/{delay_id}/send");
	let url = client.client_url("unstable/org.matrix.msc4140/", &action);

	client.post_url(&url, &json!({})).await
}

async fn join(client: &Client<'_>, room: &RoomId) -> Result<Response> {
	let url = client.url(&room_path(room, "join"));

	client.post_url(&url, &json!({})).await
}

fn deny(text: &str) -> Answer {
	Answer::Json(FORBIDDEN, json!({ "errcode": "M_FORBIDDEN", "error": text }))
}

fn text(body: &Value) -> &str { body["error"].as_str().unwrap_or_default() }
