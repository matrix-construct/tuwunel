#![cfg(test)]
#![allow(clippy::expect_used)]

use std::{
	net::TcpListener,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use axum::{
	Json, Router,
	body::Bytes,
	extract::{Path, State},
	http::StatusCode,
	routing::{get, put},
};
use futures::TryStreamExt;
use reqwest::Method;
use serde_json::{Value, from_str, json, to_vec, value::to_raw_value};
use tokio::sync::Notify;
use tuwunel_core::{
	Err, Result, implement,
	itertools::Itertools,
	ruma::{
		CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedServerName, OwnedUserId,
		RoomId, RoomVersionId, ServerName, UserId,
		api::federation::membership::{
			create_join_event::v2::Request as JoinRequest,
			create_knock_event::v1::Request as KnockRequest,
			create_leave_event::v2::Request as LeaveRequest,
		},
		events::room::member::{MembershipState, RoomMemberEventContent},
		signatures::Ed25519KeyPair,
	},
	utils::{TryReadyExt, future::within},
};
use tuwunel_matrix::{
	pdu::{PduBuilder, into_outgoing_federation},
	room_version::rules,
};
use tuwunel_service::{Services, sending::EduBuf};

use self::{
	client::{Client, poll_until, register},
	exchange::{Carried, accept, carried, invite_answer, transaction},
	federation::{send_as, submit},
	fixture::boot,
	latest::latest,
	membership_pdu::prepare,
	obligations::drained,
	queue::handed_off,
	refused::refused,
	server_keys::{key_document, key_pair, signed_event},
	sign::sign,
	state_cache::membership_update,
	stub::{Stub, serve},
	typing::{
		Transaction, a_refused_transaction_is_retried_under_its_id,
		a_repeated_typing_notice_gets_its_own_transaction,
	},
};

mod client;
mod federation;
mod fixture;

#[path = "client/answered.rs"]
mod answered;

#[path = "client/refused.rs"]
mod refused;

#[path = "client/event.rs"]
mod event;

#[path = "fixture/exchange.rs"]
mod exchange;

#[path = "fixture/latest.rs"]
mod latest;

#[expect(dead_code)] // Admitting a user is not driven here.
#[path = "client/membership.rs"]
mod membership;

#[path = "federation/membership_pdu.rs"]
mod membership_pdu;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "client/put.rs"]
mod put;

#[path = "fixture/queue.rs"]
mod queue;

#[path = "fixture/server_keys.rs"]
mod server_keys;

#[path = "fixture/sign.rs"]
mod sign;

#[path = "fixture/state_cache.rs"]
mod state_cache;

#[expect(dead_code)] // Its stubs need neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

#[path = "federation_fanout/typing.rs"]
mod typing;

/// An event's timeline key, as a queue row ends with it.
type TimelineKey = Vec<u8>;

const ALICE_TOKEN: &str = "federation-fanout-alice-access-token";
const CAROL_TOKEN: &str = "federation-fanout-carol-access-token";

// The stubs' certificate and loopback addresses pass, and each stub serves its
// own key rather than a notary's.
const OPTIONS: [&str; 4] = [
	"network.http.allow_invalid_tls_certificates=true",
	"network.http.ip_range_denylist=[]",
	"federation.keys.trusted_servers=[]",
	"logging.enable=false",
];

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// A federation peer the test plays.
///
/// It serves its key, records each transaction to it and each event one
/// carries, and countersigns the invites sent to its users. It accepts every
/// other request. Once parked, it holds the next transaction until the test
/// releases it, so later events wait queued behind the one in flight. Told to
/// refuse, it answers the next transaction with a server error.
struct Peer {
	name: OwnedServerName,
	key: Ed25519KeyPair,
	keys: CanonicalJsonObject,
	room_version: RoomVersionId,
	received: Mutex<Vec<Carried>>,
	transactions: Mutex<Vec<Transaction>>,
	refuse: AtomicBool,
	park: AtomicBool,
	arrived: Notify,
	release: Notify,
}

/// Each event this server fans out reaches the servers its producer names.
///
/// An event a peer sent is never sent back, while a local message reaches the
/// room's servers and a kick also reaches the kicked member's server, no longer
/// in the room. A join, a repeated join, a leave and a knock submitted through
/// the membership routes reach the room's servers, as does a countersigned
/// invite. The invitee's server receives no second copy of the invite. A
/// threaded reply to an unknown root reaches them although its thread effect
/// fails, and its retry sends no other event. An unsignable event or EDU does
/// not delay the other events queued with it. A repeated typing notice goes out
/// under an ID of its own, and a retried one under the ID it had.
#[test]
fn events_reach_the_servers_their_producers_name() -> Result {
	boot("federation-fanout", OPTIONS, fan_out)
}

/// A room's last local leave is queued for its servers before the room is
/// purged.
///
/// The purge hands the room's outstanding federation records off before it
/// sweeps them, so the leave's queue rows exist as the purge begins. Its
/// delivery still races the purge, which deletes the event a later send
/// would read.
#[test]
fn the_last_leave_is_queued_before_its_purge() -> Result {
	let options = OPTIONS
		.into_iter()
		.chain(["rooms.delete_after_leave=true"]);

	boot("federation-fanout-last-leave", options, last_leave)
}

async fn fan_out(services: &Services, base: &str) -> Result {
	let (room_peer, _room_stub) = peer(services, "room").await?;
	let (other, _other_stub) = peer(services, "other").await?;
	let carol_id = register(services, "carol", CAROL_TOKEN).await?;

	let alice_id = register(services, "alice", ALICE_TOKEN).await?;
	let alice = Client { services, base, token: ALICE_TOKEN };
	let room_id = alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	let joined = an_inbound_join_is_not_sent_back(services, base, &room_peer, &room_id).await?;

	a_message_reaches_the_room(&alice, &room_peer, &room_id, &joined).await?;
	a_kick_reaches_the_kicked_members_server(&alice, [&room_peer, &other], &room_id).await?;
	the_membership_routes_reach_the_room(&alice, &room_peer, &carol_id, &room_id).await?;
	an_invite_reaches_the_room_alone(&alice, [&room_peer, &other], &room_id).await?;
	a_reply_whose_thread_fails_is_sent_once(&alice, &room_peer, &room_id).await?;
	what_cannot_be_signed_holds_nothing_back(&alice, &room_peer, &room_id).await?;
	a_repeated_typing_notice_gets_its_own_transaction(services, &room_peer, &alice_id, &room_id)
		.await?;

	a_refused_transaction_is_retried_under_its_id(services, &room_peer, &alice_id, &room_id).await
}

/// A peer's join, delivered in its transaction, is stored and queued for no
/// server.
///
/// The message the next case sends shows nothing was queued ahead of it.
async fn an_inbound_join_is_not_sent_back(
	services: &Services,
	base: &str,
	peer: &Peer,
	room_id: &RoomId,
) -> Result<OwnedEventId> {
	let joined = peer
		.join(services, base, room_id, "joined")
		.await?;

	handed_off(services, &joined, DELIVERY_TIMEOUT).await?;

	assert!(!peer.has(&joined), "the peer's own join was sent back");

	Ok(joined)
}

/// A local message reaches the room's servers.
///
/// A server's transactions go out in queue order, so the peer's join, had it
/// been queued, would have reached the peer before the message.
async fn a_message_reaches_the_room(
	alice: &Client<'_>,
	peer: &Peer,
	room_id: &RoomId,
	joined: &EventId,
) -> Result {
	let message = alice
		.send_text(room_id, "fanned-out", "fanned out")
		.await?;

	peer.delivered(&message, 1).await?;

	assert!(!peer.has(joined), "the peer's own join was sent back");

	Ok(())
}

/// A kick reaches the kicked member's server as well as the room's.
///
/// The kick leaves that server with no member in the room by the time its
/// record runs, so only the kick's target names it.
async fn a_kick_reaches_the_kicked_members_server(
	alice: &Client<'_>,
	[room_peer, other]: [&Peer; 2],
	room_id: &RoomId,
) -> Result {
	let joined = other
		.join(alice.services, alice.base, room_id, "kicked")
		.await?;

	alice
		.act_on(room_id, "kick", &other.user("kicked")?)
		.await?;

	let kick = latest(alice.services, room_id).await?;

	other.delivered(&kick, 1).await?;
	room_peer.delivered(&kick, 1).await?;

	assert!(!other.has(&joined), "the member's own join was sent back");

	Ok(())
}

/// A join, a repeated join, a leave and a knock, each submitted through its
/// membership route, reach the room's servers.
///
/// The repeat comes after the first join has gone, so it is sent again, as a
/// peer's retried handshake asks.
async fn the_membership_routes_reach_the_room(
	alice: &Client<'_>,
	peer: &Peer,
	carol_id: &UserId,
	room_id: &RoomId,
) -> Result {
	let Client { services, base, .. } = *alice;
	let join = prepare(services, carol_id, room_id, MembershipState::Join).await?;
	let joining = join.pdu.clone();
	let joined = submit(services, base, JoinRequest::new, room_id, &join.event_id, joining);

	submitted(joined.await?)?;
	peer.delivered(&join.event_id, 1).await?;

	let repeated = submit(services, base, JoinRequest::new, room_id, &join.event_id, join.pdu);

	submitted(repeated.await?)?;
	peer.delivered(&join.event_id, 2).await?;

	let leave = prepare(services, carol_id, room_id, MembershipState::Leave).await?;
	let left = submit(services, base, LeaveRequest::new, room_id, &leave.event_id, leave.pdu);

	submitted(left.await?)?;
	peer.delivered(&leave.event_id, 1).await?;

	let knock_room = knock_room(services, alice, peer).await?;
	let knock = prepare(services, carol_id, &knock_room, MembershipState::Knock).await?;
	let room = &knock_room;
	let knocked = submit(services, base, KnockRequest::new, room, &knock.event_id, knock.pdu);

	submitted(knocked.await?)?;
	peer.delivered(&knock.event_id, 1).await
}

/// An invite the invitee's server countersigned reaches the room's servers.
///
/// The invitee's server has no member in the room, so it is not sent the
/// invite again.
async fn an_invite_reaches_the_room_alone(
	alice: &Client<'_>,
	[room_peer, other]: [&Peer; 2],
	room_id: &RoomId,
) -> Result {
	let services = alice.services;

	alice
		.act_on(room_id, "invite", &other.user("invitee")?)
		.await?;

	let invite = latest(services, room_id).await?;

	room_peer.delivered(&invite, 1).await?;
	handed_off(services, &invite, DELIVERY_TIMEOUT).await?;

	assert!(!other.has(&invite), "the invitee's server was sent the invite again");

	Ok(())
}

/// A threaded reply to an unknown root is stored and reaches the room's
/// servers although its thread effect fails.
///
/// A retry under its transaction ID answers the stored event and sends no
/// other.
async fn a_reply_whose_thread_fails_is_sent_once(
	alice: &Client<'_>,
	peer: &Peer,
	room_id: &RoomId,
) -> Result {
	let services = alice.services;

	let orphan = json!({
		"msgtype": "m.text",
		"body": "orphan",
		"m.relates_to": {"rel_type": "m.thread", "event_id": "$unknown:localhost"},
	});

	let path = format!("rooms/{room_id}/send/m.room.message/orphan");
	let mark = peer.mark();
	let response = alice
		.request(Method::PUT, &alice.url(&path), &orphan)
		.await?;

	let stored = latest(services, room_id).await?;
	let error = refused(response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM").await?;
	let thread_error = error["error"]
		.as_str()
		.is_some_and(|text| text.contains("thread message"));

	assert!(thread_error, "not the thread error: {error}");

	peer.delivered(&stored, 1).await?;

	let retry = alice.put_event(&path, &orphan).await?;

	handed_off(services, &stored, DELIVERY_TIMEOUT).await?;

	assert_eq!(retry, stored, "the retry answered another event");
	assert_eq!(peer.count(&stored), 1, "the peer got the reply more than once");
	assert_eq!(peer.distinct_since(mark), [stored], "the peer got another event");

	Ok(())
}

/// An event nested too deeply to sign and an EDU with a fractional number are
/// left out of the transaction that carries what was queued beside them.
///
/// Both are queued as an older version could have left them, behind a
/// transaction held in flight, so one transaction takes up all three.
#[tracing::instrument(level = "debug", skip_all)]
async fn what_cannot_be_signed_holds_nothing_back(
	alice: &Client<'_>,
	peer: &Peer,
	room_id: &RoomId,
) -> Result {
	let services = alice.services;
	let mark = peer.mark();

	peer.park.store(true, Ordering::Release);

	let held = alice
		.send_text(room_id, "unsigned-held", "held in flight")
		.await?;

	within(DELIVERY_TIMEOUT, peer.arrived.notified(), "no transaction reached the peer").await?;

	let deep = alice
		.send_text(room_id, "unsigned-deep", "deep")
		.await?;

	let last = alice
		.send_text(room_id, "unsigned-last", "last")
		.await?;

	drained(services).await;

	let pdu_id = services.timeline.get_pdu_id(&deep).await?;
	let stored = services.timeline.get_pdu_json(&deep).await?;

	services
		.timeline
		.replace_pdu(&pdu_id, &with_content(stored, nested(125)))
		.await?;

	let edu = json!({ "edu_type": "m.test", "content": { "n": 1.5 } });
	let edu = to_vec(&edu).map(EduBuf::from_vec)?;

	services
		.sending
		.send_edu_server(&peer.name, edu)?;

	peer.release.notify_one();
	peer.delivered(&last, 1).await?;

	let expected: Vec<_> = [held, last]
		.into_iter()
		.sorted_unstable()
		.collect();

	assert_eq!(peer.distinct_since(mark), expected, "the peer got another event");

	Ok(())
}

fn with_content(
	mut event: CanonicalJsonObject,
	content: CanonicalJsonObject,
) -> CanonicalJsonObject {
	event.insert("content".into(), content.into());
	event
}

/// Builds an object nesting `levels` containers, counting itself.
///
/// The least it builds is an empty object, one container, for zero as for one.
fn nested(levels: usize) -> CanonicalJsonObject {
	let wrapped = 1..levels;

	wrapped.fold(CanonicalJsonObject::new(), |inner, _| [("n".into(), inner.into())].into())
}

/// The last local member's leave is queued for the room's servers by the time
/// the room is purged, with no record left.
///
/// A transaction to the peer held in flight, carrying the message sent before
/// the leave, keeps the leave's row waiting, so it is still there once the
/// leave's request has purged the room. Released, the sender drops the row,
/// whose event the purge deleted.
async fn last_leave(services: &Services, base: &str) -> Result {
	let (peer, _stub) = peer(services, "room").await?;

	register(services, "alice", ALICE_TOKEN).await?;

	let alice = Client { services, base, token: ALICE_TOKEN };
	let room_id = alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	peer.join(services, base, &room_id, "member")
		.await?;

	peer.park.store(true, Ordering::Release);

	let held = alice
		.send_text(&room_id, "held", "held in flight")
		.await?;

	let held_id = services.timeline.get_pdu_id(&held).await?;

	within(DELIVERY_TIMEOUT, peer.arrived.notified(), "no transaction reached the peer").await?;

	alice.act(&room_id, "leave").await?;
	drained(services).await;

	let purged = services
		.short
		.get_shortroomid(&room_id)
		.await
		.is_err();

	let waiting = waiting_pdus(services, &peer.name).await?;
	let carried = peer.has(&held);

	peer.release.notify_one();

	let dropped = async || {
		waiting_pdus(services, &peer.name)
			.await
			.is_ok_and(|rows| rows.is_empty())
	};

	let left = waiting
		.iter()
		.all(|row| row.starts_with(&held_id.shortroomid()) && row != held_id.as_bytes());

	assert!(purged, "the room was not purged");
	assert!(carried, "the transaction held in flight carries the message");
	assert_eq!(waiting.len(), 1, "one event of the room waits behind it");
	assert!(left, "the room's one event after the message, its leave");
	assert!(poll_until(DELIVERY_TIMEOUT, dropped).await, "the purged leave stayed queued");

	Ok(())
}

/// Returns the events waiting in a server's queue behind any transaction in
/// flight, as their timeline keys.
///
/// A row holding an event has an empty value; any other holds an EDU.
async fn waiting_pdus(services: &Services, server: &ServerName) -> Result<Vec<TimelineKey>> {
	let prefix: Vec<u8> = server
		.as_bytes()
		.iter()
		.copied()
		.chain([0xFF])
		.collect();

	services.db["servernameevent_data"]
		.raw_stream_prefix(&prefix)
		.ready_try_filter_map(|(key, value)| {
			let event = key
				.strip_prefix(prefix.as_slice())
				.filter(|_| value.is_empty());

			Ok(event.map(<[u8]>::to_vec))
		})
		.try_collect()
		.await
}

fn submitted((status, body): (u16, String)) -> Result {
	if status != 200 {
		return Err!("the membership route answered {status}: {body}");
	}

	Ok(())
}

/// Creates a knockable room of Alice's.
///
/// The peer's server is marked joined there without a membership event.
async fn knock_room(services: &Services, alice: &Client<'_>, peer: &Peer) -> Result<OwnedRoomId> {
	let rules = json!({
		"type": "m.room.join_rules",
		"state_key": "",
		"content": {"join_rule": "knock"},
	});

	let room_id = alice
		.create_room(&json!({ "preset": "private_chat", "initial_state": [rules] }))
		.await?;

	let member = peer.user("knocked")?;
	let count = services.globals.next_count();
	let joined = membership_update(&room_id, &member, MembershipState::Join, *count);

	services
		.state_cache
		.update_membership(joined)
		.await?;

	drop(count);

	Ok(room_id)
}

/// Starts a peer under a fresh key, named for the loopback address it serves.
///
/// Dropping the returned stub stops it.
async fn peer(services: &Services, version: &str) -> Result<(Arc<Peer>, Stub)> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let name = ServerName::parse(listener.local_addr()?.to_string())?;
	let key = key_pair(version)?;
	let room_version = services
		.server
		.config
		.rooms
		.default_version
		.clone();

	let peer = Arc::new(Peer {
		keys: key_document(&name, &key)?,
		name,
		key,
		room_version,
		received: Mutex::default(),
		transactions: Mutex::default(),
		refuse: AtomicBool::new(false),
		park: AtomicBool::new(false),
		arrived: Notify::new(),
		release: Notify::new(),
	});

	let app = Router::new()
		.route("/_matrix/key/v2/server", get(server_keys))
		.route("/_matrix/federation/v1/send/{txn_id}", put(receive))
		.route("/_matrix/federation/v2/invite/{*rest}", put(countersign))
		.fallback(accept)
		.with_state(peer.clone());

	let stub = serve(services, listener, app).await?;

	Ok((peer, stub))
}

/// Joins the peer's user `local` to the room in a transaction from the peer,
/// returning the join's ID once this server has accepted it.
#[implement(Peer)]
async fn join(
	&self,
	services: &Services,
	base: &str,
	room_id: &RoomId,
	local: &str,
) -> Result<OwnedEventId> {
	let user_id = self.user(local)?;
	let content = RoomMemberEventContent::new(MembershipState::Join);
	let builder = PduBuilder::state(user_id.as_str(), &content);
	let (pdu, built) = sign(services, &user_id, room_id, builder).await?;
	let event = self.signed(built)?;
	let request = transaction(self.name.clone(), to_raw_value(&event)?);
	let (status, body) = send_as(services, base, &self.name, &self.key, request).await?;
	let results: Value = from_str(&body)?;

	if status != 200 || results["pdus"][pdu.event_id.as_str()] != json!({}) {
		return Err!("the peer's join was refused with {status}: {body}");
	}

	Ok(pdu.event_id)
}

/// Returns an event this server built as the peer sends it, in federation form
/// and signed by the peer alone.
#[implement(Peer)]
fn signed(&self, event: CanonicalJsonObject) -> Result<CanonicalJsonObject> {
	let rules = rules(&self.room_version)?;
	let event = into_outgoing_federation(event, &self.room_version);

	signed_event(unsigned(event), &self.name, &self.key, &rules.redaction)
}

#[implement(Peer)]
fn user(&self, local: &str) -> Result<OwnedUserId> {
	Ok(UserId::parse(format!("@{local}:{}", self.name))?)
}

/// Waits until transactions to the peer have carried the event at least
/// `times` times, failing once [`DELIVERY_TIMEOUT`] passes.
#[implement(Peer)]
async fn delivered(&self, event_id: &EventId, times: usize) -> Result {
	let delivered = async || self.count(event_id) >= times;

	if !poll_until(DELIVERY_TIMEOUT, delivered).await {
		return Err!("{event_id} reached {} fewer than {times} times", self.name);
	}

	Ok(())
}

#[implement(Peer)]
#[inline]
fn has(&self, event_id: &EventId) -> bool { self.count(event_id) > 0 }

#[implement(Peer)]
fn count(&self, event_id: &EventId) -> usize {
	self.received
		.lock()
		.expect("received events")
		.iter()
		.filter(|(id, _)| id == event_id)
		.count()
}

/// Returns how many events transactions to the peer have carried.
#[implement(Peer)]
fn mark(&self) -> usize {
	self.received
		.lock()
		.expect("received events")
		.len()
}

/// Returns the distinct events transactions to the peer carried after `mark`.
#[implement(Peer)]
fn distinct_since(&self, mark: usize) -> Vec<OwnedEventId> {
	self.received
		.lock()
		.expect("received events")
		.iter()
		.skip(mark)
		.map(|(event_id, _)| event_id.clone())
		.sorted_unstable()
		.dedup()
		.collect()
}

/// Returns the event with its signatures removed, for the peer to sign afresh.
fn unsigned(mut event: CanonicalJsonObject) -> CanonicalJsonObject {
	event.remove("signatures");
	event
}

async fn server_keys(State(peer): State<Arc<Peer>>) -> Json<CanonicalJsonObject> {
	Json(peer.keys.clone())
}

/// Records a transaction to the peer with the events it carries, and accepts
/// it unless told to refuse.
///
/// When parked, it records the events and signals their arrival before it
/// waits for the test's release, and answers only after that.
async fn receive(
	State(peer): State<Arc<Peer>>,
	Path(id): Path<String>,
	body: Bytes,
) -> (StatusCode, Json<Value>) {
	peer.transactions
		.lock()
		.expect("received transactions")
		.push(Transaction::new(id, &body));

	if peer.refuse.swap(false, Ordering::AcqRel) {
		return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
	}

	peer.received
		.lock()
		.expect("received events")
		.extend(carried(&body, &peer.room_version));

	if peer.park.swap(false, Ordering::AcqRel) {
		peer.arrived.notify_one();
		peer.release.notified().await;
	}

	(StatusCode::OK, accept().await)
}

async fn countersign(State(peer): State<Arc<Peer>>, body: Bytes) -> (StatusCode, Json<Value>) {
	invite_answer(&body, &peer.name, &[&peer.key])
}
