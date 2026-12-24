use std::{
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};

use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use futures::future::pending;
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{
		CanonicalJsonObject, OwnedRoomId, RoomId, UserId, serde::Base64,
		signatures::Ed25519KeyPair,
	},
	utils::future::within,
};
use tuwunel_matrix::{pdu::MAX_PDU_BYTES, room_version::rules};
use tuwunel_service::Services;

use super::{
	ALICE_TOKEN, Peer,
	client::{Client, register},
	peer,
	refused::refused,
	server_keys::{key_pair, signed_event},
	unsigned,
};

const POLICY_KEY_ID: &str = "ed25519:policy_server";

/// How long a leave may take when the policy server never answers.
///
/// It lies between the server's own limit for that answer and the federation
/// read timeout, which would end the wait too late to send the leave on.
const SILENCE: Duration = Duration::from_secs(20);

/// What a peer was asked about leaves, and how it answers.
///
/// Requests for a template are counted apart from the leaves sent back, since a
/// peer may be asked and then passed over. The peer is also the policy server
/// of a room that names it.
pub(crate) struct Leaves {
	asked: AtomicUsize,
	taken: Mutex<Vec<Value>>,

	/// Answer a make_leave with a template of another membership.
	mislead: AtomicBool,

	policy_key: Ed25519KeyPair,
	policy_asked: AtomicUsize,
	verdict: Mutex<Verdict>,
}

#[derive(Clone, Copy, Debug)]
enum Verdict {
	Sign,
	Refuse,

	/// It never answers.
	Silent,
}

/// The last local member's leave goes through another server, and the room is
/// purged whether or not one takes it.
///
/// The leave is best effort, so a room whose servers all fail it must not stay
/// behind.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn last_leave(services: &Services, base: &str) -> Result {
	let (first, _first_stub) = peer(services, "first").await?;
	let (second, _second_stub) = peer(services, "second").await?;
	let alice_id = register(services, "alice", ALICE_TOKEN).await?;
	let alice = Client { services, base, token: ALICE_TOKEN };

	one_server_takes_the_leave(&alice, &alice_id, &first).await?;
	the_policy_server_judges_the_leave(&alice, &alice_id, &first).await?;
	a_refusal_does_not_stop_a_deletion(&alice, &alice_id, &first).await?;
	a_leave_too_large_to_send_is_refused(&alice, &alice_id, &first).await?;
	wrong_templates_are_passed_over(&alice, [&first, &second]).await?;
	a_silent_policy_server_keeps_nobody(&alice, &first, &second).await
}

pub(crate) async fn make_leave(
	State(peer): State<Arc<Peer>>,
	Path((room_id, user_id)): Path<(String, String)>,
) -> Json<Value> {
	peer.leaves.asked.fetch_add(1, Ordering::AcqRel);

	let membership = match peer.leaves.mislead.load(Ordering::Acquire) {
		| true => "join",
		| false => "leave",
	};

	let event = json!({
		"type": "m.room.member",
		"content": { "membership": membership },
		"room_id": room_id,
		"sender": user_id,
		"state_key": user_id,
		"depth": 10,
		"prev_events": [],
		"auth_events": [],
	});

	Json(json!({ "room_version": peer.room_version, "event": event }))
}

pub(crate) async fn send_leave(
	State(peer): State<Arc<Peer>>,
	Json(event): Json<Value>,
) -> Json<Value> {
	peer.leaves
		.taken
		.lock()
		.expect("taken leaves")
		.push(event);

	Json(json!({}))
}

/// Answers as the policy server of a room that names the peer.
///
/// The peer's verdict decides whether it signs the event, refuses it or never
/// answers. Each request is counted.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn policy_sign(
	State(peer): State<Arc<Peer>>,
	Json(event): Json<CanonicalJsonObject>,
) -> (StatusCode, Json<Value>) {
	peer.leaves
		.policy_asked
		.fetch_add(1, Ordering::AcqRel);

	let verdict = *peer.leaves.verdict.lock().expect("verdict");

	match verdict {
		| Verdict::Silent => pending().await,
		| Verdict::Refuse => {
			let error = json!({ "errcode": "M_FORBIDDEN", "error": "Refused by the policy." });

			(StatusCode::BAD_REQUEST, Json(error))
		},
		| Verdict::Sign => {
			let rules = rules(&peer.room_version).expect("a supported room version");
			let key = &peer.leaves.policy_key;
			let signed = signed_event(unsigned(event), &peer.name, key, &rules.redaction)
				.expect("a signable event");

			(StatusCode::OK, Json(json!(signed["signatures"])))
		},
	}
}

/// The peer has taken the leave by the time the request answers.
///
/// Nothing sends it afterwards, since the purge leaves no event to send. It
/// carries the name the user had in that room, not their own.
#[tracing::instrument(level = "debug", skip_all)]
async fn one_server_takes_the_leave(
	alice: &Client<'_>,
	alice_id: &UserId,
	peer: &Peer,
) -> Result {
	let room_id = shared_room(alice, &[peer]).await?;
	let named = json!({ "membership": "join", "displayname": "Alice of the room" });

	alice
		.put(&format!("profile/{alice_id}/displayname"), &json!({ "displayname": "Alice" }))
		.await?;

	alice
		.put(&format!("rooms/{room_id}/state/m.room.member/{alice_id}"), &named)
		.await?;

	alice.act(&room_id, "leave").await?;

	let taken = peer.leaves.taken();
	let [leave] = taken.as_slice() else {
		panic!("the peer took other than one leave: {taken:?}");
	};

	assert_eq!(leave["type"], "m.room.member");
	assert_eq!(leave["state_key"], alice_id.as_str());
	assert_eq!(leave["content"]["membership"], "leave");
	assert_eq!(leave["content"]["displayname"], named["displayname"]);
	assert_purged(alice.services, &room_id).await;

	Ok(())
}

/// The room's policy server is asked about the last leave, as about any other.
///
/// Its refusal is the client's, and leaves the user and the room as they were.
/// Its signature goes out with the leave.
#[tracing::instrument(level = "debug", skip_all)]
async fn the_policy_server_judges_the_leave(
	alice: &Client<'_>,
	alice_id: &UserId,
	peer: &Peer,
) -> Result {
	let services = alice.services;
	let room_id = guarded_room(alice, &[peer], peer).await?;
	let taken = peer.leaves.taken().len();
	let forbidden = (StatusCode::BAD_REQUEST, "M_FORBIDDEN");

	peer.leaves.judge(Verdict::Refuse);
	assert_leave_refused(alice, alice_id, &room_id, &json!({}), forbidden).await?;

	assert_eq!(peer.leaves.taken().len(), taken, "the refused leave was sent");

	peer.leaves.judge(Verdict::Sign);
	alice.act(&room_id, "leave").await?;

	assert!(peer.last_leave_signed_by(peer), "the leave lacks the policy server's signature");
	assert_purged(services, &room_id).await;

	Ok(())
}

#[implement(Leaves)]
#[inline]
fn judge(&self, verdict: Verdict) { *self.verdict.lock().expect("verdict") = verdict; }

/// Asks to leave a room and expects the refusal, which changes nothing.
///
/// The refusal is the expected status and errcode, and the user stays joined.
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_leave_refused(
	alice: &Client<'_>,
	alice_id: &UserId,
	room_id: &RoomId,
	body: &Value,
	(status, errcode): (StatusCode, &str),
) -> Result {
	let url = alice.url(&format!("rooms/{room_id}/leave"));
	let refusal = alice.post_url(&url, body).await?;

	refused(refusal, status, errcode).await?;

	let joined = alice
		.services
		.state_cache
		.is_joined(alice_id, room_id)
		.await;

	assert!(joined, "the refused leave took effect");

	Ok(())
}

#[implement(Peer)]
fn last_leave_signed_by(&self, guard: &Peer) -> bool {
	self.leaves
		.taken()
		.last()
		.is_some_and(|leave| leave["signatures"][guard.name.as_str()][POLICY_KEY_ID].is_string())
}

/// Deleting a room removes its members without asking its policy server.
///
/// A refusal would otherwise leave them in a room that is gone.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_refusal_does_not_stop_a_deletion(
	alice: &Client<'_>,
	alice_id: &UserId,
	peer: &Peer,
) -> Result {
	let services = alice.services;
	let room_id = guarded_room(alice, &[peer], peer).await?;
	let asked = peer.leaves.policy_asked.load(Ordering::Acquire);
	let state_lock = services.state.mutex.lock(&room_id).await;

	peer.leaves.judge(Verdict::Refuse);

	let deleted = services
		.delete
		.delete_room(&room_id, false, state_lock)
		.await?;

	assert_eq!(deleted.kicked_users, [alice_id], "alice was not removed");
	assert_eq!(peer.leaves.policy_asked.load(Ordering::Acquire), asked, "the policy was asked");
	assert_purged(services, &room_id).await;

	Ok(())
}

/// A last leave whose reason is too long for any event is the client's error.
///
/// No other server is asked, and the user and the room stay as they were. In a
/// disabled room, which asks no other server at all, the answer is the same.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_leave_too_large_to_send_is_refused(
	alice: &Client<'_>,
	alice_id: &UserId,
	peer: &Peer,
) -> Result {
	let long = json!({ "reason": "a".repeat(MAX_PDU_BYTES) });
	let too_large = (StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE");

	for disabled in [false, true] {
		let room_id = shared_room(alice, &[peer]).await?;
		let asked = peer.leaves.asked();

		if disabled {
			alice.services.metadata.disable_room(&room_id);
		}

		assert_leave_refused(alice, alice_id, &room_id, &long, too_large).await?;

		assert_eq!(peer.leaves.asked(), asked, "disabled {disabled}: the peer was asked");

		alice.act(&room_id, "leave").await?;

		assert_eq!(peer.leaves.asked() > asked, !disabled, "disabled {disabled}: who was asked");
		assert_purged(alice.services, &room_id).await;
	}

	Ok(())
}

/// A room shared with the peers that names one of them as the policy server.
///
/// That one signs what the room's making asks of it.
#[tracing::instrument(level = "debug", skip_all)]
async fn guarded_room(alice: &Client<'_>, peers: &[&Peer], guard: &Peer) -> Result<OwnedRoomId> {
	guard.leaves.judge(Verdict::Sign);

	let room_id = shared_room(alice, peers).await?;
	let public_key: Base64 = Base64::new(guard.leaves.policy_key.public_key().to_vec());
	let policy = json!({ "via": guard.name, "public_keys": { "ed25519": public_key } });

	alice
		.put(&format!("rooms/{room_id}/state/m.room.policy/"), &policy)
		.await?;

	Ok(room_id)
}

/// Two servers whose templates are for another event are both asked, and
/// neither is sent the leave.
///
/// The order they are asked in is not fixed. A template checked only after the
/// search ended would leave one of them unasked.
#[tracing::instrument(level = "debug", skip_all)]
async fn wrong_templates_are_passed_over(alice: &Client<'_>, peers: [&Peer; 2]) -> Result {
	let room_id = shared_room(alice, &peers).await?;
	let before = peers.map(|peer| (peer.leaves.asked(), peer.leaves.taken().len()));

	for peer in peers {
		peer.leaves.mislead.store(true, Ordering::Release);
	}

	alice.act(&room_id, "leave").await?;

	peers
		.into_iter()
		.zip(before)
		.for_each(|(peer, (asked, taken))| {
			let (name, leaves) = (&peer.name, &peer.leaves);

			assert_eq!(leaves.asked(), asked.saturating_add(1), "{name} was not asked");
			assert_eq!(leaves.taken().len(), taken, "{name} was sent the leave");
		});

	assert_purged(alice.services, &room_id).await;

	Ok(())
}

/// A policy server that never answers delays the last leave only briefly.
///
/// The other peer takes the leave without the policy server's signature, and the
/// silent one is recorded as failing, so the next event does not wait for it
/// again.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_silent_policy_server_keeps_nobody(
	alice: &Client<'_>,
	taker: &Peer,
	silent: &Peer,
) -> Result {
	let services = alice.services;
	let room_id = guarded_room(alice, &[taker, silent], silent).await?;
	let taken = taker.leaves.taken().len();
	let failing = async || {
		services
			.federation
			.peer_has_failures(&silent.name)
			.await
	};

	assert!(!failing().await, "the silent peer was failing before");

	silent.leaves.judge(Verdict::Silent);
	silent
		.leaves
		.mislead
		.store(true, Ordering::Release);

	taker
		.leaves
		.mislead
		.store(false, Ordering::Release);

	within(SILENCE, alice.act(&room_id, "leave"), "the silence held the leave back").await??;

	let taken_since = taker.leaves.taken().len().saturating_sub(taken);

	assert_eq!(taken_since, 1, "the silence kept the leave back");
	assert!(!taker.last_leave_signed_by(silent), "a silent policy server signed the leave");
	assert!(failing().await, "the silence was not recorded");
	assert_purged(services, &room_id).await;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn shared_room(alice: &Client<'_>, peers: &[&Peer]) -> Result<OwnedRoomId> {
	let room_id = alice
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	for peer in peers {
		peer.join(alice.services, alice.base, &room_id, "member")
			.await?;
	}

	Ok(room_id)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_purged(services: &Services, room_id: &RoomId) {
	let shortroomid = services.short.get_shortroomid(room_id).await;

	assert!(shortroomid.is_err(), "the room was not purged");
}

#[implement(Leaves)]
pub(crate) fn new() -> Result<Self> {
	Ok(Self {
		asked: AtomicUsize::default(),
		taken: Mutex::default(),
		mislead: AtomicBool::default(),
		policy_key: key_pair("policy_server")?,
		policy_asked: AtomicUsize::default(),
		verdict: Mutex::new(Verdict::Sign),
	})
}

#[implement(Leaves)]
#[inline]
fn asked(&self) -> usize { self.asked.load(Ordering::Acquire) }

#[implement(Leaves)]
#[inline]
fn taken(&self) -> Vec<Value> { self.taken.lock().expect("taken leaves").clone() }
