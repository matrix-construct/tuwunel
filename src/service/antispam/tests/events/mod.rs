//! A receiver enabling `check_event_for_spam` is asked about the messages
//! local users send and the events other servers' users send.
//!
//! Redactions and power events are never asked about, nor are this server's
//! own events when they come back from another server. Each test answers the
//! receivers by hand at a listener, so it can hold an answer while it checks
//! what the server does meanwhile.

mod held;
mod joins;
mod received;

use std::{
	pin::{Pin, pin},
	sync::atomic::Ordering,
	task::Waker,
	time::Duration,
};

use futures::future::join;
use ruma::{
	OwnedEventId, RoomId, RoomVersionId, ServerName, UserId,
	events::room::{
		message::RoomMessageEventContent, policy::RoomPolicyEventContent,
		topic::RoomTopicEventContent,
	},
	room_id,
	serde::Base64,
	server_name,
	signatures::Ed25519KeyPair,
	user_id,
};
use serde_json::{Value as JsonValue, from_slice, from_value, json, value::to_raw_value};
use tokio::{
	io::{AsyncWriteExt, BufReader},
	net::{TcpListener, TcpStream},
	time::timeout,
};
use tuwunel_core::{
	Result,
	config::{Figment, antispam::Callback},
	utils::result::NotFound,
};
use tuwunel_matrix::{Event, PduEvent, pdu::PduBuilder};

use super::{Recorded, SECRET, WAIT, listen, request, response};
use crate::{
	Services,
	federation::Classification,
	rooms::timeline::{Backfilled, Message, RoomMutexGuard},
	test_utils::{
		Fixture, alice, creator_join, fixture, invite_only, leaves, poll_once, receive,
		remote_create, remote_key, remote_signed, send, timeline_room,
	},
	transaction_ids::{RoomScope, RoomTxn},
};

type SignedEvent = (OwnedEventId, JsonValue);

/// A remote room this server follows from its create event.
struct RemoteRoom {
	/// Signs the events a test adds to the room as the remote.
	key: Ed25519KeyPair,

	/// The IDs of the create event and the creator's join, which a message
	/// cites.
	auth: [OwnedEventId; 2],

	/// The creator's join, signed by the remote and not yet received.
	join: SignedEvent,
}

const EVENT_CHECK: &str = "check_event_for_spam";

const SEND: RoomScope<'static> = RoomScope::Send("m.room.message");

const OK: &str = "HTTP/1.1 200 OK";

const FAILED: &str = "HTTP/1.1 500 Internal Server Error";

const SPAM: &str = r#"{"errcode":"M_FORBIDDEN","error":"Spam."}"#;

/// How long a test waits to show no request came.
const QUIET: Duration = Duration::from_millis(200);

/// A local message is asked about while its room is unlocked, and stored once
/// allowed.
///
/// Only the receiver enabling the callback is asked, about the event that is
/// stored, with an empty `unsigned`.
#[tokio::test]
async fn a_message_is_asked_while_the_room_is_free() -> Result {
	let config = |base: &str| {
		checking(base).merge(("antispam.b", receiver(base, "b", &["user_may_invite"])))
	};

	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!asked:localhost");

	local_room(services, room).await?;

	let answer = async {
		let (recorded, stream) = asked(&listener).await;
		let free = timeout(WAIT, services.state.mutex.lock(room))
			.await
			.is_ok();

		reply(stream, OK, "{}").await;

		(recorded, free)
	};

	let (sent, (recorded, free)) = join(message(services, room, "hello"), answer).await;
	let sent = sent?;
	let event = asked_event(&recorded);
	let stored = services.timeline.get_pdu_id(&sent).await;
	let others = connects(&listener).await;

	assert_eq!(recorded.line, "POST /a/check_event_for_spam HTTP/1.1");
	assert!(free, "the room is free while the receiver answers");
	assert_eq!(event["event_id"], json!(sent), "about the stored event");
	assert_eq!(event["content"]["body"], "hello");
	assert_eq!(event["unsigned"], json!({}));
	assert!(stored.is_ok(), "stored once allowed");
	assert!(!others, "the receiver without the callback is never asked");
	assert_eq!(services.antispam.metrics()[Callback::CheckEventForSpam].allowed, 1);

	Ok(())
}

/// Whether a request connects within `QUIET`.
///
/// A test that rules a request out waits this long for none to come; the
/// connection is accepted and dropped unanswered.
#[tracing::instrument(level = "debug", skip_all)]
async fn connects(listener: &TcpListener) -> bool {
	timeout(QUIET, listener.accept()).await.is_ok()
}

fn checking(base: &str) -> Figment { only(receiver(base, "a", &[EVENT_CHECK])) }

fn only(entry: JsonValue) -> Figment { Figment::new().merge(("antispam.a", entry)) }

fn receiver(base: &str, id: &str, callbacks: &[&str]) -> JsonValue {
	json!({
		"base_url": format!("{base}/{id}"),
		"authorization": SECRET,
		"enabled_callbacks": callbacks,
	})
}

/// Starts a listener, then a server whose configuration `config` builds from
/// the listener's address.
///
/// `None` on the parent side of the fixture's run, as `fixture` returns it.
async fn serving<Config>(config: Config) -> Result<Option<(TcpListener, Fixture)>>
where
	Config: FnOnce(&str) -> Figment,
{
	let (listener, base) = listen().await;
	let fixture = fixture(config(&base)).await?;

	Ok(fixture.map(|fixture| (listener, fixture)))
}

/// A refused message stores nothing and leaves the room's frontier as it was.
///
/// A deny, as a 403 or as a 400 `M_FORBIDDEN`, is the client's 403 with the
/// receiver's text; a receiver failing closed is a 503 the client retries.
#[tokio::test]
async fn a_refused_message_leaves_nothing() -> Result {
	let Some((listener, fixture)) = serving(closed).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!refused:localhost");

	local_room(services, room).await?;

	let before = leaves(services, room).await;
	let unavailable = "M_UNKNOWN: The server's antispam service is unavailable.";
	let cases = [
		("HTTP/1.1 403 Forbidden", SPAM, 403, "M_FORBIDDEN: Spam."),
		("HTTP/1.1 400 Bad Request", SPAM, 403, "M_FORBIDDEN: Spam."),
		(FAILED, "{}", 503, unavailable),
	];

	for (status, body, code, text) in cases {
		let answer = answered(&listener, status, body);
		let (sent, recorded) = join(message(services, room, status), answer).await;
		let error = sent.expect_err("the message is refused");
		let stored = services
			.timeline
			.get_pdu_id(&asked_id(&recorded))
			.await;

		let response = services
			.transaction_ids
			.existing_room_txnid(room_txn(room, status), SEND)
			.await;

		assert_eq!(error.status_code().as_u16(), code, "{status}");
		assert_eq!(error.sanitized_message(), text, "{status}");
		assert!(stored.is_missing(), "{status}: the asked event is not stored");
		assert!(response.is_missing(), "{status}: nor its transaction's response");
	}

	assert_eq!(leaves(services, room).await, before, "the room's frontier is unchanged");

	Ok(())
}

fn closed(base: &str) -> Figment {
	let closed = json!({(EVENT_CHECK): false});

	only(with(receiver(base, "a", &[EVENT_CHECK]), "fail_open", closed))
}

fn with(mut entry: JsonValue, key: &str, value: JsonValue) -> JsonValue {
	entry[key] = value;
	entry
}

/// A receiver that cannot answer admits the message by default.
///
/// The callback fails open unless configured otherwise, and the fault is
/// counted as admitted.
#[tokio::test]
async fn an_unanswered_check_stores_the_message() -> Result {
	let Some((listener, fixture)) = serving(checking).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!open:localhost");

	local_room(services, room).await?;

	let answer = answered(&listener, FAILED, "{}");
	let (sent, _) = join(message(services, room, "open"), answer).await;
	let stored = services.timeline.get_pdu_id(&sent?).await;

	assert!(stored.is_ok(), "the message is stored");
	assert_eq!(services.antispam.metrics()[Callback::CheckEventForSpam].fault_open, 1);

	Ok(())
}

/// A message whose room changed while it was asked about is built again, and
/// not asked about again.
///
/// The rebuild runs under the room's lock, where no receiver round trip may
/// wait; it differs from the asked event only in fields the body leaves out.
#[tokio::test]
async fn a_rebuilt_message_is_not_asked_again() -> Result {
	let Some((listener, fixture)) = serving(checking).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!rebuilt:localhost");

	local_room(services, room).await?;

	let answer = async {
		let (recorded, stream) = asked(&listener).await;
		let topic = change_topic(services, room).await;

		reply(stream, OK, "{}").await;

		(recorded, topic)
	};

	let (sent, (recorded, topic)) = join(message(services, room, "moved"), answer).await;
	let (sent, topic) = (sent?, topic?);
	let stored = services.timeline.get_pdu(&sent).await?;
	let cites_topic = stored.prev_events().any(|prev| *prev == topic);
	let again = connects(&listener).await;

	assert_ne!(asked_id(&recorded), sent, "the stored event is the rebuilt one");
	assert!(cites_topic, "which follows the topic that moved the room");
	assert!(!again, "and was never asked about");

	Ok(())
}

/// Receivers that do not enable the callback do no work beyond the
/// configuration read.
///
/// No window opens on a send, so a message queued behind it lands after it;
/// no body is built for a sent, received or backfilled event, and no request
/// is made.
#[tokio::test]
async fn an_unenabled_check_does_no_work() -> Result {
	let config =
		|base: &str| only(receiver(base, "a", &["user_may_invite", "user_may_join_room"]));

	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!quiet:localhost");

	local_room(services, room).await?;

	let cites_send = held_through(services, text_message(room, "quiet")).await?;
	let remote_room_id = room_id!("!quiet:remote.example");
	let RemoteRoom { key, auth, join: creator } = remote_room(services, remote_room_id).await?;
	let received = remote_message(&key, remote_room_id, &auth, "received")?;
	let backfilled = remote_message(&key, remote_room_id, &auth, "earlier")?;

	receive(services, remote(), remote_room_id, creator).await?;

	let received = receive(services, remote(), remote_room_id, received).await?;
	let backfilled = backfill(services, remote_room_id, backfilled).await?;
	let connected = connects(&listener).await;
	let bodies = services
		.antispam
		.event_bodies
		.load(Ordering::Relaxed);

	assert!(cites_send, "the send held the room throughout");
	assert!(received.is_some(), "the received message is accepted");
	assert!(matches!(backfilled, Backfilled::Prepended), "and the backfilled one prepended");
	assert_eq!(bodies, 0, "no body built");
	assert!(!connected, "no receiver asked");
	assert_eq!(services.antispam.metrics()[Callback::CheckEventForSpam].asks(), 0);

	Ok(())
}

/// Sends a message with another queued behind it on the room, reporting
/// whether the queued one cites it: whether the send held the room throughout.
async fn held_through(services: &Services, message: Message<'_>) -> Result<bool> {
	let (sent, landed) = contended(services, message).await?;
	let cites_send = landed.prev_events().any(|prev| *prev == sent);

	Ok(cites_send)
}

/// Sends a message with another queued behind it on the room, returning the
/// sent event's ID and the queued event.
///
/// The contender queues on the room lock while the send holds it, so it takes
/// the room only once the send releases it: after the send's event when the
/// send holds the room throughout, before it otherwise.
async fn contended(
	services: &Services,
	message: Message<'_>,
) -> Result<(OwnedEventId, PduEvent)> {
	let room = message.txn.room_id;
	let send_lock = services.timeline.lock_send(room).await;
	let state_lock = services.state.mutex.lock(room).await;
	let meanwhile = pin!(services.state.mutex.lock(room));
	let meanwhile = queued(meanwhile);
	let sent = services
		.timeline
		.build_and_append_message(message, state_lock, &send_lock);

	let (sent, landed) = join(sent, land(services, room, meanwhile)).await;
	let landed = services.timeline.get_pdu(&landed?).await?;

	Ok((sent?, landed))
}

fn queued<Lock>(mut lock: Pin<&mut Lock>) -> Pin<&mut Lock>
where
	Lock: Future,
{
	assert!(poll_once(lock.as_mut(), Waker::noop()).is_pending(), "the room is held");

	lock
}

/// Alice's text message as `/send` carries it.
///
/// Its text is also its transaction's ID, so each message a test sends answers
/// a transaction of its own.
fn text_message<'a>(room: &'a RoomId, text: &'a str) -> Message<'a> {
	Message {
		pdu_builder: PduBuilder::timeline(&RoomMessageEventContent::text_plain(text)),
		txn: room_txn(room, text),
		scope: SEND,
		admin_channel: false,
	}
}

/// A message the room's policy server refuses is never asked about.
///
/// The policy server is this server, backed off, so with its `fail_open` off
/// it refuses the send at once, before any receiver would be asked.
#[tokio::test]
async fn a_policy_refusal_is_not_asked_about() -> Result {
	let Some((listener, fixture)) = serving(checking).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!policy:localhost");

	policy_room(services, room).await?;

	let error = message(services, room, "unsigned")
		.await
		.expect_err("the policy server refuses the send");

	let connected = connects(&listener).await;
	let by_policy = error
		.sanitized_message()
		.contains("policy server");

	assert_eq!(error.status_code().as_u16(), 503, "{error}");
	assert!(by_policy, "{error}");
	assert!(!connected, "no receiver asked");

	Ok(())
}

/// Creates a room of Alice's whose policy server is this server, backed off.
///
/// The recorded failure backs the server off from itself, so asking it ends
/// at once without a verdict and `fail_open` alone decides the send.
async fn policy_room(services: &Services, room: &RoomId) -> Result {
	let via = services.globals.server_name();
	let policy = RoomPolicyEventContent::new(via.to_owned(), Base64::new(vec![1; 32]));

	local_room(services, room).await?;

	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(PduBuilder::state("", &policy), alice(), room, &state_lock)
		.await?;

	drop(state_lock);
	services
		.federation
		.record_failure(via, Classification::Transient);

	Ok(())
}

/// A message the room's policy server lets through unsigned is still asked
/// about.
///
/// With its `fail_open` on, the backed-off policy server admits the send,
/// and the receiver is asked once, after it.
#[tokio::test]
async fn a_policy_failing_open_still_asks() -> Result {
	let config = |base: &str| checking(base).merge(("rooms.policy_server.fail_open", true));
	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!unsigned:localhost");

	policy_room(services, room).await?;

	let answer = answered(&listener, OK, "{}");
	let (sent, recorded) = join(message(services, room, "unsigned"), answer).await;
	let sent = sent?;
	let again = connects(&listener).await;

	assert_eq!(asked_id(&recorded), sent, "the stored event was asked about");
	assert!(!again, "once");

	Ok(())
}

/// A suspended user's message keeps its room held throughout, so it is
/// neither signed nor asked about outside the lock.
///
/// The send checks under the lock whether the room may take a suspended
/// sender's message, so a message queued behind the send lands after it, even
/// in a room with a policy server; the receiver is asked under that hold.
#[tokio::test]
async fn a_suspended_sender_keeps_the_room_held() -> Result {
	let config = |base: &str| checking(base).merge(("rooms.policy_server.fail_open", true));
	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!suspended:localhost");

	policy_room(services, room).await?;
	services.users.set_suspended(alice(), alice());

	let message = Message {
		admin_channel: true,
		..text_message(room, "suspended")
	};

	let answer = answered(&listener, OK, "{}");
	let (sent, recorded) = join(contended(services, message), answer).await;
	let (sent, landed) = sent?;
	let cites_send = landed.prev_events().any(|prev| *prev == sent);

	assert!(cites_send, "the send held the room throughout");
	assert_eq!(asked_id(&recorded), sent, "the held message was asked about");

	Ok(())
}

/// With no receiver asking, a room with a policy server stays held throughout
/// only a message its caller admitted to the server's admins.
///
/// The send takes that admission from the caller rather than reading the
/// sender's suspension again. An admitted message lands before the one queued
/// behind it; any other is signed with the room released, so the queued one
/// lands first.
#[tokio::test]
async fn only_an_admitted_message_holds_a_policy_room() -> Result {
	let config = Figment::new().merge(("rooms.policy_server.fail_open", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!admitted:localhost");

	policy_room(services, room).await?;

	let admitted = Message {
		admin_channel: true,
		..text_message(room, "admitted")
	};

	let admitted = held_through(services, admitted).await?;
	let signed = held_through(services, text_message(room, "signed")).await?;

	assert!(admitted, "the admitted message held the room throughout");
	assert!(!signed, "the other released it for the policy server");

	Ok(())
}

async fn local_room(services: &Services, room: &RoomId) -> Result {
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice(), &state_lock).await
}

/// Sends Alice's message as `/send` does, its text the transaction's ID.
async fn message(services: &Services, room: &RoomId, text: &str) -> Result<OwnedEventId> {
	let send_lock = services.timeline.lock_send(room).await;
	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_message(text_message(room, text), state_lock, &send_lock)
		.await
}

fn room_txn<'a>(room: &'a RoomId, txn_id: &'a str) -> RoomTxn<'a> {
	RoomTxn {
		user_id: alice(),
		device_id: None,
		txn_id: txn_id.into(),
		room_id: room,
	}
}

async fn land<Lock>(services: &Services, room: &RoomId, state_lock: Lock) -> Result<OwnedEventId>
where
	Lock: Future<Output = RoomMutexGuard>,
{
	let state_lock = state_lock.await;
	let content = json!({"msgtype": "m.text", "body": "meanwhile"});

	send(services, room, alice(), content, &state_lock).await
}

async fn change_topic(services: &Services, room: &RoomId) -> Result<OwnedEventId> {
	let state_lock = services.state.mutex.lock(room).await;
	let topic = RoomTopicEventContent::new("moved".to_owned());

	services
		.timeline
		.build_and_append_pdu(PduBuilder::state("", &topic), alice(), room, &state_lock)
		.await
}

async fn answered(listener: &TcpListener, status: &str, body: &str) -> Recorded {
	let (recorded, stream) = asked(listener).await;

	reply(stream, status, body).await;

	recorded
}

/// Reads one request, which must come within `WAIT`.
async fn asked(listener: &TcpListener) -> (Recorded, BufReader<TcpStream>) {
	timeout(WAIT, request(listener))
		.await
		.expect("the receiver was asked")
}

#[tracing::instrument(level = "debug", skip_all)]
async fn reply(mut stream: BufReader<TcpStream>, status: &str, body: &str) {
	stream
		.get_mut()
		.write_all(response(status, body).as_bytes())
		.await
		.expect("answer written");
}

fn asked_event(recorded: &Recorded) -> JsonValue {
	let body: JsonValue = from_slice(&recorded.body).expect("JSON body");

	body["event"].clone()
}

fn asked_id(recorded: &Recorded) -> OwnedEventId {
	let event_id = asked_event(recorded)["event_id"].clone();

	from_value(event_id).expect("an event ID")
}

/// Creates a remote room whose create event this server holds in its timeline.
async fn remote_room(services: &Services, room: &RoomId) -> Result<RemoteRoom> {
	let (server, creator) = (remote(), bob());
	let key = remote_key(services, server)?;
	let create = remote_signed(server, &key, &RoomVersionId::V11, remote_create(room, creator))?;
	let create_id = create.0.clone();

	timeline_room(services, room, [create]).await?;

	let join = creator_join(room, creator.as_str(), &create_id);
	let join = remote_signed(server, &key, &RoomVersionId::V11, join)?;
	let auth = [create_id, join.0.clone()];

	Ok(RemoteRoom { key, auth, join })
}

/// Bob's message in a remote room, following his join.
fn remote_message(
	key: &Ed25519KeyPair,
	room: &RoomId,
	[create_id, join_id]: &[OwnedEventId; 2],
	text: &str,
) -> Result<SignedEvent> {
	let message = json!({
		"type": "m.room.message",
		"content": { "msgtype": "m.text", "body": text },
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 3,
		"depth": 3,
		"prev_events": [join_id],
		"auth_events": [create_id, join_id],
	});

	remote_signed(remote(), key, &RoomVersionId::V11, message)
}

async fn backfill(
	services: &Services,
	room: &RoomId,
	(_, event): SignedEvent,
) -> Result<Backfilled> {
	let pdu = to_raw_value(&event)?;

	services
		.timeline
		.backfill_pdu(room, remote(), pdu)
		.await
}

fn remote() -> &'static ServerName { server_name!("remote.example") }

fn bob() -> &'static UserId { user_id!("@bob:remote.example") }
