#![cfg(test)]
#![allow(clippy::expect_used)]

use std::{
	net::TcpListener,
	pin::pin,
	slice::from_ref,
	time::{Duration, Instant, SystemTime},
};

use axum::http::StatusCode;
use futures::{
	StreamExt, TryFutureExt, TryStreamExt,
	future::{Either, ready, select},
};
use reqwest::Method;
use serde_json::{Value, from_str, from_value, json, value::to_raw_value};
use tokio::time::timeout;
use tuwunel_core::{
	Err, Result, err, implement,
	itertools::Itertools,
	result::NotFound,
	ruma::{
		CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId, OwnedUserId,
		RoomId, UserId,
		events::{
			StateEventType,
			room::{
				member::{MembershipState, RoomMemberEventContent},
				message::RoomMessageEventContent,
				policy::RoomPolicyEventContent,
				redaction::RoomRedactionEventContent,
				topic::RoomTopicEventContent,
			},
		},
		serde::{Base64, Raw},
	},
	utils::{future::within, time::timepoint_from_now},
};
use tuwunel_matrix::{
	Event, event::gen_event_id, pdu::PduBuilder, room::state::resolution::StateMap,
};
use tuwunel_service::{
	Services,
	resolver::{cache::CachedDest, fed::FedDest},
};

use self::{
	client::{Client, register},
	exchange::transaction,
	federation::send_as,
	fixture::boot,
	placement::{
		a_message_backfilled_meanwhile_is_refused, a_relayed_copy_waits_for_the_append,
		a_send_backfilled_first_is_refused, a_send_backfilled_first_was_not_stored,
		an_invite_backfilled_first_is_refused, backfill_skips_an_event_being_appended,
		backfill_waits_for_a_redaction_being_signed,
	},
	policy::{KEY_ID, Mode, Policy, serve},
	queue::handed_off,
	redaction::a_redaction_during_the_window_applies,
	server_keys::key_pair,
	state_cache::membership_update,
	sticky::a_refused_withheld_event_loses_its_visibility,
	stub::server_name,
	wait::{WAIT, waiting},
};

mod client;
#[path = "fixture/exchange.rs"]
mod exchange;
#[expect(dead_code)] // Membership routes are not driven here.
mod federation;
mod fixture;
#[path = "client/get.rs"]
mod get;
#[path = "fixture/obligations.rs"]
mod obligations;
#[path = "policy_sign_window/placement.rs"]
mod placement;
#[path = "policy_sign_window/policy.rs"]
mod policy;
#[path = "fixture/queue.rs"]
mod queue;
#[path = "policy_sign_window/redaction.rs"]
mod redaction;
#[path = "client/room_event.rs"]
mod room_event;
#[path = "fixture/server_keys.rs"]
mod server_keys;
#[path = "fixture/sign.rs"]
mod sign;
#[path = "fixture/state_cache.rs"]
mod state_cache;
#[path = "policy_sign_window/sticky.rs"]
mod sticky;
#[path = "fixture/stub.rs"]
mod stub;
#[path = "fixture/wait.rs"]
mod wait;

const ALICE_TOKEN: &str = "policy-sign-window-alice-access-token";
const BOB_TOKEN: &str = "policy-sign-window-bob-access-token";
const MESSAGE: &str = "m.room.message";
const UNSTABLE_POLICY: &str = "org.matrix.msc4284.policy";

// The stub supplies its own key and parallel boots fit the tracing thread slots.
const STUB_OPTIONS: [&str; 2] =
	["federation.keys.trusted_servers=[]", "database.pool.max_workers=64"];

// The policy server request timeout of the boot whose policy server stalls.
const TIMEOUT: Duration = Duration::from_secs(1);

// How long a send to a stalled policy server may take to be refused.
const STALLED: Duration = Duration::from_secs(10);

// How long the test waits for that send at all. It outlasts every timeout on
// the path, so a slow refusal fails the elapsed check instead of being dropped
// while the server still serves it.
const HANG: Duration = Duration::from_mins(1);

const LOCKED: &str = "the room stayed locked in the window";

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Alice, who owns each case's room, and Bob, who joins it.
///
/// Each case takes a fresh room from `room`, so cases share only the users and
/// the policy server.
struct Harness<'a> {
	services: &'a Services,
	policy: &'a Policy,
	alice: Client<'a>,
	bob: Client<'a>,
	alice_id: OwnedUserId,
	bob_id: OwnedUserId,
}

type Sent = (StatusCode, Value);

/// MSC4284: a client's message leaves its room unlocked while the room's policy
/// server signs it.
///
/// Others may append meanwhile; a state change rebuilds the message and signs
/// it again under the lock. Messages in one room still take turns, a retried
/// transaction waits for the first, a redaction keeps the room held and a
/// refusal stores nothing. A copy relayed back is stored once, whether it
/// arrives during the window, waits for a redaction's room or arrives while the
/// send appends. Backfill and a send of one event store it once, and a send or
/// a remote invite whose event backfill stored first fails with a conflict. A
/// sticky event withheld by the room's state loses its visibility once the
/// policy server refuses it. A redaction of a message still being signed applies
/// when the message is stored.
#[test]
fn policy_signing_leaves_the_room_unlocked() -> Result {
	let options = stub_options().chain(["rooms.policy_server.request_timeout=60"]);

	boot("policy-sign-window", options, exercise)
}

/// MSC4284: a policy server that never answers is given up on at the timeout.
///
/// The client is told the policy server is unavailable, nothing is stored, and
/// this server backs off from the policy server.
#[test]
fn an_unanswered_policy_server_times_out() -> Result {
	let request_timeout = format!("rooms.policy_server.request_timeout={}", TIMEOUT.as_secs());
	let options = stub_options().chain(["logging.enable=false", request_timeout.as_str()]);

	boot("policy-sign-timeout", options, stalled)
}

/// MSC4284: a room's policy server may run under this server's own name.
///
/// The signing request goes to the address the name resolves to, and the
/// stored message keeps both signatures under the one name.
#[test]
fn a_policy_server_may_share_the_server_name() -> Result {
	let options = stub_options().chain(["logging.enable=false"]);

	boot("policy-sign-self", options, shared_name)
}

fn stub_options<'a>() -> impl Iterator<Item = &'a str> {
	stub::OPTIONS.into_iter().chain(STUB_OPTIONS)
}

// clippy before 1.94 counts awaited futures as stack
#[rustversion::attr(
	before(1.94),
	allow(clippy::allow_attributes, clippy::large_stack_frames)
)]
#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let name = server_name(&listener)?;
	let (policy, _stub) = serve(services, listener, name, Mode::Answer).await?;
	let h = Harness::new(services, base, &policy).await?;

	others_append_during_the_window(&h, &h.room(1).await?).await?;
	a_state_change_rebuilds_the_message(&h, &h.room(2).await?).await?;
	a_policy_change_rebuilds_the_message(&h, &h.room(9).await?).await?;
	a_sender_removed_meanwhile_is_refused(&h, &h.room(3).await?).await?;
	a_retried_transaction_waits_for_the_first(&h, &h.room(4).await?).await?;
	messages_keep_their_arrival_order(&h, &h.room(5).await?).await?;
	a_redaction_keeps_the_room_held(&h, &h.room(6).await?).await?;
	a_refusal_stores_nothing(&h, &h.room(7).await?).await?;
	a_relayed_copy_is_stored_once(&h, &h.room(8).await?).await?;
	a_refused_send_hands_off_no_relayed_copy(&h, &h.room(18).await?).await?;
	a_relayed_redaction_waits_for_its_signer(&h, &h.room(11).await?).await?;
	a_relayed_copy_waits_for_the_append(&h, &h.room(12).await?).await?;
	a_send_backfilled_first_is_refused(&h, &h.room(13).await?).await?;
	backfill_skips_an_event_being_appended(&h, &h.room(14).await?).await?;
	backfill_waits_for_a_redaction_being_signed(&h, &h.room(20).await?).await?;
	a_message_backfilled_meanwhile_is_refused(&h, &h.room(15).await?).await?;
	a_send_backfilled_first_was_not_stored(&h, &h.room(16).await?).await?;
	an_invite_backfilled_first_is_refused(&h, &h.room(17).await?).await?;
	a_refused_withheld_event_loses_its_visibility(&h, &h.room(10).await?).await?;
	a_redaction_during_the_window_applies(&h, &h.room(19).await?).await?;

	policy.all_authorized()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stalled(services: &Services, base: &str) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let name = server_name(&listener)?;
	let (policy, _stub) = serve(services, listener, name, Mode::Stall).await?;
	let h = Harness::new(services, base, &policy).await?;

	an_unanswered_request_times_out(&h, &h.room(1).await?).await?;

	policy.all_authorized()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn shared_name(services: &Services, base: &str) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let address = listener.local_addr()?;
	let own = services.globals.server_name();
	let (policy, _stub) = serve(services, listener, own.to_owned(), Mode::Answer).await?;
	let route = CachedDest {
		dest: FedDest::Literal(address),
		host: own.as_str().into(),
		expire: timepoint_from_now(Duration::from_hours(1))?,
		since: SystemTime::now(),
		srv: false,
	};

	services
		.resolver
		.cache
		.set_destination(own, &route);

	let h = Harness::new(services, base, &policy).await?;
	let room_id = h
		.alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	h.protect(&room_id).await?;
	a_policy_server_may_share_its_name(&h, &room_id).await?;

	policy.all_authorized()
}

/// Bob's message lands while Alice's waits for its signature.
///
/// The state lock is free in that window, and both events stay forward
/// extremities until the next message cites them.
async fn others_append_during_the_window(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let content = text("one");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t1", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let meanwhile =
		within(WAIT, h.append(room_id, &h.bob_id, message("meanwhile")), LOCKED).await;

	h.policy.release.notify_one();

	let event_id = sent_event(sent.await?)?;
	let meanwhile = meanwhile??;
	let leaves = sorted([meanwhile, event_id]);

	assert_eq!(h.extremities(room_id).await, leaves);

	let next = send(&h.alice, room_id, MESSAGE, "t1b", &text("two")).await?;
	let next = sent_event(next)?;

	assert_eq!(h.prev_events(&next).await?, leaves, "the next message cites both leaves");
	assert_eq!(h.extremities(room_id).await, [next]);

	Ok(())
}

/// A state change while the message waits discards it.
///
/// The message is built again on the new state and signed again under the
/// lock, and the first build is never stored. A retry of the send answers the
/// rebuilt event without another signing request.
async fn a_state_change_rebuilds_the_message(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let content = text("rebuilt");
	let sent = h.park_and_send(&h.bob, room_id, MESSAGE, "t2", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let topic = PduBuilder::state("", &RoomTopicEventContent::new("moved".into()));
	let topic = within(WAIT, h.append(room_id, &h.alice_id, topic), LOCKED).await;

	h.policy.release.notify_one();

	let event_id = sent_event(sent.await?)?;
	let topic = topic??;
	let asked = h.asked(room_id, &h.bob_id);
	let first = h.event_id(&asked[0])?;
	let state = &h.services.state;

	assert_eq!(asked.len(), 2, "the rebuilt message is signed again");
	assert!(h.prev_events(&event_id).await?.contains(&topic));
	assert_ne!(first, event_id);
	let stored = h.services.timeline.get_pdu_id(&first).await;

	assert!(stored.is_err(), "the first build was stored");
	assert_eq!(
		state.pdu_shortstatehash(&event_id).await?,
		state.get_room_shortstatehash(room_id).await?,
	);

	let retry = sent_event(send(&h.bob, room_id, MESSAGE, "t2", &content).await?)?;

	assert_eq!(retry, event_id, "the retry answered another event");
	assert_eq!(h.asked_count(room_id, &h.bob_id), 2, "the retry was signed again");

	Ok(())
}

/// Disabling the policy while a message waits lets it proceed unsigned.
///
/// Redacting the room's policy event leaves room state as it was. The older
/// unstable event does not take over, so the message is built again and goes out
/// without the policy server's signature.
async fn a_policy_change_rebuilds_the_message(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let other = key_pair("other")?;
	let public_key: Base64 = Base64::new(other.public_key().to_vec());
	let older = json!({ "via": h.policy.name, "public_key": public_key });
	let older = PduBuilder {
		event_type: UNSTABLE_POLICY.into(),
		content: Raw::new(&from_value(older)?)?,
		state_key: Some("".into()),
		..PduBuilder::default()
	};

	h.append(room_id, &h.alice_id, older).await?;

	let policy = h
		.services
		.state_accessor
		.room_state_get(room_id, &StateEventType::RoomPolicy, "")
		.await?;

	let content = text("stale");
	let sent = h.park_and_send(&h.bob, room_id, MESSAGE, "t9", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let redaction = RoomRedactionEventContent::new_v11(policy.event_id.clone());
	let redaction = PduBuilder {
		redacts: Some(policy.event_id),
		..PduBuilder::timeline(&redaction)
	};

	let redacted = within(WAIT, h.append(room_id, &h.alice_id, redaction), LOCKED).await;

	h.policy.release.notify_one();

	let sent = sent.await?;

	redacted??;

	let event_id = sent_event(sent)?;
	let asked = h.asked(room_id, &h.bob_id);
	let stored = h
		.services
		.timeline
		.get_pdu_json(&event_id)
		.await?;

	let signed = stored["signatures"]
		.as_object()
		.is_some_and(|signatures| signatures.contains_key(h.policy.name.as_str()));

	assert_eq!(asked.len(), 1, "asked under a policy that is off");
	assert_ne!(event_id, h.event_id(&asked[0])?, "the message was not built again");
	assert!(!signed, "sent with the signature of a policy that is off");

	Ok(())
}

/// Bob, kicked while his message waits, is refused.
///
/// The kick changes room state, so the message is built again, and the auth
/// check on the new state refuses it.
async fn a_sender_removed_meanwhile_is_refused(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let content = text("too late");
	let sent = h.park_and_send(&h.bob, room_id, MESSAGE, "t3", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let kick = RoomMemberEventContent::new(MembershipState::Leave);
	let kick = PduBuilder::state(h.bob_id.as_str(), &kick);
	let kick = within(WAIT, h.append(room_id, &h.alice_id, kick), LOCKED).await;

	h.policy.release.notify_one();

	let (status, body) = sent.await?;
	let kick = kick??;

	assert_eq!(status, StatusCode::FORBIDDEN);
	assert_eq!(body["errcode"], "M_FORBIDDEN");
	assert_eq!(h.latest(room_id).await?, kick);

	Ok(())
}

/// A retried transaction waits for the request it repeats.
///
/// Both answer the same event, which the policy server was asked about once.
async fn a_retried_transaction_waits_for_the_first(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let content = text("once");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t4", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let retry = send(&h.alice, room_id, MESSAGE, "t4", &content);
	let retry = pin!(retry);
	let retry = waiting(retry).await;

	h.policy.release.notify_one();

	let event_id = sent_event(sent.await?)?;
	let retry = retry.ok_or_else(|| err!("the retry did not wait for the first request"))?;

	assert_eq!(sent_event(retry.await?)?, event_id);
	assert_eq!(h.asked_count(room_id, &h.alice_id), 1, "the retry was signed too");

	Ok(())
}

/// Bob's message waits for Alice's, which arrived first.
///
/// The room's messages take turns, so Bob's is built after Alice's is stored
/// and cites it.
async fn messages_keep_their_arrival_order(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let content = text("first");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t5", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let later_content = text("second");
	let later = send(&h.bob, room_id, MESSAGE, "t5", &later_content);
	let later = pin!(later);
	let later = waiting(later).await;

	h.policy.release.notify_one();

	let first = sent_event(sent.await?)?;
	let later = later.ok_or_else(|| err!("Bob's message did not wait for Alice's"))?;
	let second = sent_event(later.await?)?;

	assert_eq!(h.prev_events(&second).await?, [first]);
	assert_eq!(h.latest(room_id).await?, second);

	Ok(())
}

/// A redaction sent as a message holds the room while it is signed.
///
/// Whether its sender may redact depends on the redacted event, so it keeps
/// the continuous hold.
async fn a_redaction_keeps_the_room_held(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let target = send(&h.alice, room_id, MESSAGE, "t6", &text("gone")).await?;
	let redaction = json!({ "redacts": sent_event(target)? });
	let sent = h.park_and_send(&h.alice, room_id, "m.room.redaction", "t6b", &redaction);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let unlocked = timeout(WAIT, h.services.state.mutex.lock(room_id))
		.await
		.is_ok();

	h.policy.release.notify_one();
	sent_event(sent.await?)?;

	assert!(!unlocked, "the room was unlocked while the redaction was signed");

	Ok(())
}

/// A refused message stores nothing and records no transaction.
///
/// The policy server's error reaches the client, and a retry of the same
/// transaction asks the policy server again.
async fn a_refusal_stores_nothing(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let before = (h.extremities(room_id).await, h.latest(room_id).await?);

	h.policy.refuse(room_id);

	let (status, body) = send(&h.alice, room_id, MESSAGE, "t7", &text("no")).await?;
	let after = (h.extremities(room_id).await, h.latest(room_id).await?);

	assert_eq!(status, StatusCode::BAD_REQUEST, "the policy server's answer is relayed");
	assert_eq!(body["errcode"], "M_FORBIDDEN");
	assert_eq!(after, before);

	send(&h.alice, room_id, MESSAGE, "t7", &text("no")).await?;

	assert_eq!(h.asked_count(room_id, &h.alice_id), 2, "the retry was answered from a record");

	Ok(())
}

/// A copy of the waiting message relayed back meanwhile is stored only once.
///
/// The policy server relays the copy in a transaction, which this server
/// stores while the room is unlocked, and the send answers it rather than
/// storing the message again. A retry of the send returns the same event ID
/// without asking the policy server to sign again. The copy keeps the state it
/// was accepted on, and the send hands it to the room's servers once.
async fn a_relayed_copy_is_stored_once(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let state = h
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let state = h.state_ids(state).await?;
	let members = h.members(room_id).await;
	let content = text("relayed");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t8", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let delivered = within(WAIT, h.relay(&relayed), LOCKED).await;
	let stored_meanwhile = h
		.services
		.timeline
		.get_pdu_id(&event_id)
		.await
		.is_ok();

	h.policy.release.notify_one();

	let answered = sent_event(sent.await?)?;
	let (status, body) = delivered??;

	let results: Value = from_str(&body)?;
	let rows = h.timeline_row_count(room_id, &event_id).await;
	let state_before = h
		.services
		.state
		.pdu_shortstatehash(&event_id)
		.await?;

	let state_before = h.state_ids(state_before).await?;

	assert_eq!(status, 200, "the transaction was refused: {body}");
	assert_eq!(results["pdus"][event_id.as_str()], json!({}), "the copy was refused: {body}");
	assert!(stored_meanwhile, "the relayed copy was not stored while the send waited");
	assert_eq!(answered, event_id);
	assert_eq!(rows, 1, "the relayed message has more than one timeline row");
	assert!(!h.outlier(&event_id).await?, "the accepted copy kept its outlier row");
	assert_eq!(state_before, state, "the copy's state before is not the room's");
	assert_eq!(h.extremities(room_id).await, from_ref(&event_id));
	assert_eq!(h.members(room_id).await, members);

	let asked = h.asked_count(room_id, &h.alice_id);
	let retry = sent_event(send(&h.alice, room_id, MESSAGE, "t8", &content).await?)?;

	assert_eq!(retry, event_id, "the retry answered another event");
	assert_eq!(h.asked_count(room_id, &h.alice_id), asked, "the retry was signed again");
	assert_eq!(h.delivered(&event_id).await?, 1, "the copy was not handed off once");

	Ok(())
}

/// A copy relayed back before the policy server refuses its send is stored,
/// and the failed send hands it to no server.
///
/// Ingress never sends an event back, and the refusal fails the send before
/// it looks for a relayed copy, so the copy gets no fan-out from it.
async fn a_refused_send_hands_off_no_relayed_copy(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let content = text("refused after relay");
	let sent = h.park_and_send(&h.alice, room_id, MESSAGE, "t20", &content);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let relayed = h.asked(room_id, &h.alice_id).remove(0);
	let event_id = h.event_id(&relayed)?;
	let delivered = within(WAIT, h.relay(&relayed), LOCKED).await;

	h.policy.refuse(room_id);
	h.policy.release.notify_one();

	let (status, error) = sent.await?;
	let (relay_status, body) = delivered??;

	assert_eq!(relay_status, 200, "the transaction was refused: {body}");
	assert_eq!(status, StatusCode::BAD_REQUEST, "the policy server's answer is relayed");
	assert_eq!(error["errcode"], "M_FORBIDDEN");
	assert_eq!(h.timeline_row_count(room_id, &event_id).await, 1, "the copy is stored");
	assert_eq!(h.delivered(&event_id).await?, 0, "the failed send handed the copy off");

	Ok(())
}

/// A copy of a redaction relayed back while it is signed is stored only once.
///
/// The redaction keeps the room held while it is signed, so the copy waits for
/// the room without claiming the event. Once the signer stores the redaction,
/// the copy is accepted at its timeline position rather than appended again.
async fn a_relayed_redaction_waits_for_its_signer(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let target = send(&h.alice, room_id, MESSAGE, "t12", &text("gone")).await?;
	let redaction = json!({ "redacts": sent_event(target)? });
	let state = h
		.services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let members = h.members(room_id).await;
	let sent = h.park_and_send(&h.alice, room_id, "m.room.redaction", "t12b", &redaction);
	let sent = pin!(sent);
	let sent = parked(h.policy, sent).await?;
	let relayed = h
		.asked(room_id, &h.alice_id)
		.pop()
		.ok_or_else(|| err!("the policy server was not asked about the redaction"))?;

	let event_id = h.event_id(&relayed)?;
	let relay = h.relay(&relayed);
	let relay = pin!(relay);
	let relay = waiting(relay).await;
	let outlier_meanwhile = h.outlier(&event_id).await?;
	let claimed_meanwhile = h
		.services
		.timeline
		.mutex_event
		.contains(&event_id);

	h.policy.release.notify_one();

	let answered = sent_event(sent.await?)?;
	let relay = relay.ok_or_else(|| err!("the copy was handled while the room was held"))?;
	let (status, body) = relay.await?;
	let results: Value = from_str(&body)?;
	let rows = h.timeline_row_count(room_id, &event_id).await;
	let state_before = h
		.services
		.state
		.pdu_shortstatehash(&event_id)
		.await?;

	assert_eq!(status, 200, "the transaction was refused: {body}");
	assert_eq!(results["pdus"][event_id.as_str()], json!({}), "the copy was refused: {body}");
	assert!(outlier_meanwhile, "the copy was not an outlier while it waited");
	assert!(!claimed_meanwhile, "the copy claimed the event while it waited for the room");
	assert_eq!(answered, event_id);
	assert_eq!(rows, 1, "the relayed redaction has more than one timeline row");
	assert!(!h.outlier(&event_id).await?, "the stored redaction kept its outlier row");
	assert_eq!(state_before, state, "the redaction's state before is not its signer's");
	assert_eq!(h.extremities(room_id).await, from_ref(&event_id));
	assert_eq!(h.members(room_id).await, members);

	Ok(())
}

/// A message whose policy server never answers is refused at the timeout.
///
/// The client is told the policy server is unavailable and may retry, nothing
/// is stored, and the policy server is backed off.
async fn an_unanswered_request_times_out(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let before = (h.extremities(room_id).await, h.latest(room_id).await?);
	let content = text("unanswered");
	let started = Instant::now();
	let sent = send(&h.alice, room_id, MESSAGE, "t10", &content);
	let (status, body) =
		within(HANG, sent, "the send to a stalled policy server never finished").await??;

	let elapsed = started.elapsed();
	let after = (h.extremities(room_id).await, h.latest(room_id).await?);
	let backoff = h
		.services
		.federation
		.peer_backoff(&h.policy.name)
		.await;

	assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
	assert_eq!(body["errcode"], "M_UNKNOWN");
	assert!(
		body["error"]
			.as_str()
			.is_some_and(|e| e.contains("unavailable")),
		"{body}"
	);
	assert!(
		(TIMEOUT..STALLED).contains(&elapsed),
		"refused after {elapsed:?}, not at the timeout"
	);
	assert_eq!(after, before);
	assert_eq!(h.asked_count(room_id, &h.alice_id), 1, "the policy server was not asked");
	assert!(backoff.is_some(), "the policy server is not backed off");

	Ok(())
}

/// A policy server under this server's own name signs beside it.
///
/// The stored message carries this server's signature and the policy server's
/// under the same name, neither replacing the other.
async fn a_policy_server_may_share_its_name(h: &Harness<'_>, room_id: &RoomId) -> Result {
	let sent = send(&h.alice, room_id, MESSAGE, "t11", &text("shared")).await?;
	let event_id = sent_event(sent)?;
	let pdu = h
		.services
		.timeline
		.get_pdu_json(&event_id)
		.await?;

	let name = h.services.globals.server_name().as_str();
	let (key_id, _) = h.services.server_keys.active_verify_key();
	let signatures = pdu
		.get("signatures")
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|signatures| signatures.get(name))
		.and_then(CanonicalJsonValue::as_object)
		.ok_or_else(|| err!("the stored message carries no signature from {name}"))?;

	assert_eq!(h.asked_count(room_id, &h.alice_id), 1, "the policy server was not asked");
	assert!(signatures.contains_key(key_id.as_str()), "this server's signature is gone");
	assert!(signatures.contains_key(KEY_ID), "the policy server's signature is missing");
	assert_eq!(signatures.len(), 2, "unexpected signatures: {signatures:?}");

	Ok(())
}

/// Registers Alice and Bob, with the policy server the cases share.
///
/// Each boot starts on a fresh database, so the two register anew in each.
#[implement(Harness, generics = "<'a>", params = "<'a>")]
async fn new(services: &'a Services, base: &'a str, policy: &'a Policy) -> Result<Self> {
	let alice_id = register(services, "alice", ALICE_TOKEN).await?;
	let bob_id = register(services, "bob", BOB_TOKEN).await?;

	Ok(Self {
		services,
		policy,
		alice: Client { services, base, token: ALICE_TOKEN },
		bob: Client { services, base, token: BOB_TOKEN },
		alice_id,
		bob_id,
	})
}

/// A public room of Alice's that Bob joined, whose policy server is the stub.
///
/// The stub's server is marked joined without a membership event.
#[implement(Harness, params = "<'_>")]
async fn room(&self, n: usize) -> Result<OwnedRoomId> {
	let room_id = self
		.alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	self.bob
		.post(&format!("rooms/{room_id}/join"), &json!({}))
		.await?;

	let member = UserId::parse(format!("@policy{n}:{}", self.policy.name))?;
	let count = self.services.globals.next_count();
	let joined = membership_update(&room_id, &member, MembershipState::Join, *count);

	self.services
		.state_cache
		.update_membership(joined)
		.await?;

	drop(count);
	self.protect(&room_id).await?;

	Ok(room_id)
}

/// Names the stub as the room's policy server.
///
/// The event publishes the stub's key, which every later message's policy
/// signature must verify under.
#[implement(Harness, params = "<'_>")]
async fn protect(&self, room_id: &RoomId) -> Result {
	let public_key = Base64::new(self.policy.key.public_key().to_vec());
	let content = RoomPolicyEventContent::new(self.policy.name.clone(), public_key);

	self.append(room_id, &self.alice_id, PduBuilder::state("", &content))
		.await?;

	Ok(())
}

#[implement(Harness, params = "<'_>")]
async fn park_and_send(
	&self,
	client: &Client<'_>,
	room_id: &RoomId,
	event_type: &str,
	txn_id: &str,
	content: &Value,
) -> Result<Sent> {
	self.policy.park(room_id);

	send(client, room_id, event_type, txn_id, content).await
}

#[implement(Harness, params = "<'_>")]
async fn append(
	&self,
	room_id: &RoomId,
	sender: &UserId,
	builder: PduBuilder,
) -> Result<OwnedEventId> {
	let state_lock = self.services.state.mutex.lock(room_id).await;

	self.services
		.timeline
		.build_and_append_pdu(builder, sender, room_id, &state_lock)
		.await
}

#[implement(Harness, params = "<'_>")]
async fn extremities(&self, room_id: &RoomId) -> Vec<OwnedEventId> {
	let extremities: Vec<_> = self
		.services
		.state
		.get_forward_extremities(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await;

	sorted(extremities)
}

#[implement(Harness, params = "<'_>")]
async fn timeline_row_count(&self, room_id: &RoomId, event_id: &EventId) -> usize {
	self.services
		.timeline
		.pdus(None, room_id, None)
		.try_filter(|(_, pdu)| ready(pdu.event_id == event_id))
		.count()
		.await
}

/// Whether the event has an outlier row.
///
/// Only a missing row reads as absent; any other read error is returned.
#[implement(Harness, params = "<'_>")]
async fn outlier(&self, event_id: &EventId) -> Result<bool> {
	self.services
		.timeline
		.outlier_pdu_exists(event_id)
		.await
		.present()
		.map(|row| row.is_some())
}

/// Reads a snapshot's state, to compare by content rather than by snapshot ID.
///
/// A local state event's snapshot takes a fresh ID, so the federation path can
/// store the same state again under another.
#[implement(Harness, params = "<'_>")]
async fn state_ids(&self, shortstatehash: u64) -> Result<StateMap<OwnedEventId>> {
	self.services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.map_ok(|entries| entries.into_iter().collect())
		.await
}

#[implement(Harness, params = "<'_>")]
async fn members(&self, room_id: &RoomId) -> Vec<OwnedUserId> {
	self.services
		.state_cache
		.room_members(room_id)
		.map(ToOwned::to_owned)
		.collect()
		.await
}

#[implement(Harness, params = "<'_>")]
async fn prev_events(&self, event_id: &EventId) -> Result<Vec<OwnedEventId>> {
	let pdu = self.services.timeline.get_pdu(event_id).await?;
	let prev_events = sorted(pdu.prev_events().map(ToOwned::to_owned));

	Ok(prev_events)
}

#[implement(Harness, params = "<'_>")]
async fn latest(&self, room_id: &RoomId) -> Result<OwnedEventId> {
	let pdu = self
		.services
		.timeline
		.latest_pdu_in_room(room_id)
		.await?;

	Ok(pdu.event_id)
}

/// Waits until the event's records have run and its queue rows are delivered,
/// returning how many transactions to the policy server carried it.
///
/// Counting only after the queue has drained makes a count of zero mean the
/// event was never handed to the policy server, not that it is still on its
/// way.
#[implement(Harness, params = "<'_>")]
async fn delivered(&self, event_id: &EventId) -> Result<usize> {
	handed_off(self.services, event_id, DELIVERY_TIMEOUT).await?;

	let count = self
		.policy
		.delivered
		.lock()
		.expect("delivered events")
		.iter()
		.filter(|id| *id == event_id)
		.count();

	Ok(count)
}

/// The events the policy server was asked about in a room, from one sender.
///
/// They come in arrival order, so the first is the sender's first build.
#[implement(Harness, params = "<'_>")]
fn asked(&self, room_id: &RoomId, sender: &UserId) -> Vec<CanonicalJsonObject> {
	self.policy
		.seen
		.lock()
		.expect("seen events")
		.iter()
		.filter(|event| sent_by(event, room_id, sender))
		.cloned()
		.collect()
}

/// Counts the signing requests the policy server got for the sender's events
/// in the room.
#[implement(Harness, params = "<'_>")]
fn asked_count(&self, room_id: &RoomId, sender: &UserId) -> usize {
	self.policy
		.seen
		.lock()
		.expect("seen events")
		.iter()
		.filter(|event| sent_by(event, room_id, sender))
		.count()
}

#[implement(Harness, params = "<'_>")]
fn event_id(&self, event: &CanonicalJsonObject) -> Result<OwnedEventId> {
	gen_event_id(event, &self.policy.room_version)
}

/// Relays an event to this server from the policy server, in a transaction.
///
/// The policy server signs the request with its key, which this server fetches
/// from it.
#[implement(Harness, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn relay(&self, event: &CanonicalJsonObject) -> Result<(u16, String)> {
	let origin = &self.policy.name;
	let request = transaction(origin.clone(), to_raw_value(event)?);

	send_as(self.services, self.alice.base, origin, &self.policy.server_key, request).await
}

/// Polls a request until the policy server parks the signing request it makes.
///
/// The request is handed back still pending, for the case to finish once it
/// releases the policy server.
async fn parked<F>(policy: &Policy, request: F) -> Result<F>
where
	F: Future + Unpin,
{
	match select(request, pin!(policy.arrived.notified())).await {
		| Either::Left(_) => Err!("the request finished before its policy server answered"),
		| Either::Right(((), request)) => Ok(request),
	}
}

async fn send(
	client: &Client<'_>,
	room_id: &RoomId,
	event_type: &str,
	txn_id: &str,
	content: &Value,
) -> Result<Sent> {
	let url = client.url(&format!("rooms/{room_id}/send/{event_type}/{txn_id}"));
	let response = client.request(Method::PUT, &url, content).await?;
	let status = response.status();

	Ok((status, response.json().await?))
}

fn sent_event((status, body): Sent) -> Result<OwnedEventId> {
	if status != StatusCode::OK {
		return Err!("the send failed with {status}: {body}");
	}

	body["event_id"]
		.as_str()
		.ok_or_else(|| err!("the send answered no event_id: {body}"))?
		.try_into()
		.map_err(|e| err!("the send answered an invalid event_id: {e}"))
}

fn text(body: &str) -> Value { json!({ "msgtype": "m.text", "body": body }) }

fn message(body: &str) -> PduBuilder {
	PduBuilder::timeline(&RoomMessageEventContent::text_plain(body))
}

fn sent_by(event: &CanonicalJsonObject, room_id: &RoomId, sender: &UserId) -> bool {
	field(event, "room_id") == Some(room_id.as_str())
		&& field(event, "sender") == Some(sender.as_str())
}

fn field<'a>(event: &'a CanonicalJsonObject, name: &str) -> Option<&'a str> {
	event
		.get(name)
		.and_then(CanonicalJsonValue::as_str)
}

fn sorted<I>(event_ids: I) -> Vec<OwnedEventId>
where
	I: IntoIterator<Item = OwnedEventId>,
{
	event_ids.into_iter().sorted_unstable().collect()
}
