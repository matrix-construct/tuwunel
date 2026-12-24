use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
	Json,
	extract::{Path, State},
};
use serde_json::{Value, json};
use tuwunel_core::{
	Result, implement,
	ruma::{OwnedRoomId, RoomId, UserId},
};
use tuwunel_service::Services;

use super::{
	ALICE_TOKEN, Peer,
	client::{Client, register},
	peer,
};

/// What a peer was asked about leaves, and how it answers.
///
/// Requests for a template are counted apart from the leaves sent back, since a
/// peer may be asked and then passed over.
#[derive(Default)]
pub(crate) struct Leaves {
	asked: AtomicUsize,
	taken: Mutex<Vec<Value>>,

	/// Answer a make_leave with a template of another membership.
	mislead: AtomicBool,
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
	wrong_templates_are_passed_over(&alice, [&first, &second]).await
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

/// The peer has taken the leave by the time the request answers.
///
/// Nothing sends it afterwards, since the purge leaves no event to send.
#[tracing::instrument(level = "debug", skip_all)]
async fn one_server_takes_the_leave(
	alice: &Client<'_>,
	alice_id: &UserId,
	peer: &Peer,
) -> Result {
	let room_id = shared_room(alice, &[peer]).await?;

	alice.act(&room_id, "leave").await?;

	let taken = peer.leaves.taken();
	let [leave] = taken.as_slice() else {
		panic!("the peer took other than one leave: {taken:?}");
	};

	assert_eq!(leave["type"], "m.room.member");
	assert_eq!(leave["state_key"], alice_id.as_str());
	assert_eq!(leave["content"]["membership"], "leave");
	assert_purged(alice.services, &room_id).await;

	Ok(())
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
#[inline]
fn asked(&self) -> usize { self.asked.load(Ordering::Acquire) }

#[implement(Leaves)]
#[inline]
fn taken(&self) -> Vec<Value> { self.taken.lock().expect("taken leaves").clone() }
