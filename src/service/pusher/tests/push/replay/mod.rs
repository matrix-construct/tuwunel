//! Push evaluates a federated event against the members its replay changes.
//!
//! The replay of the room's next state is staged after push evaluates the
//! event, so push reads what the replay changes from its preparation.

use std::iter::empty;

use futures::future::try_join_all;
use ruma::{OwnedEventId, RoomId, UserId, event_id, events::StateEventType, room_id, user_id};
use serde_json::{from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::PduEvent;

use super::{alice, bob, room_with};
use crate::{
	Services,
	pusher::Push,
	rooms::state_compressor::{CompressedState, CompressedStateEvent},
	test_utils::{fixture, pdu_json, put_member_count_rule, store_outlier, with_state_key},
};

/// Push notifies a local user the replay makes joined, and leaves out a joined
/// one it makes leave.
///
/// Carol is joined as indexed and Dave is not; the replay swaps them, and Bob,
/// whom it leaves alone, is notified as before.
#[tokio::test]
async fn notifies_joining_and_retained_members_only() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!replayed:localhost");

	room_with(services, room, alice(), &[bob(), carol()]).await?;
	services
		.users
		.create(dave(), Some("password"), None)
		.await?;

	let push = evaluated(services, room, &[(dave(), "join"), (carol(), "leave")]).await?;
	let notified: Vec<_> = push
		.notified(room)
		.map(|(_, user)| user)
		.collect();

	assert!(notified.iter().any(|user| user == dave()), "the joined member is notified");
	assert!(notified.iter().any(|user| user == bob()), "as is a member it keeps");
	assert!(!notified.iter().any(|user| user == carol()), "but not the one it removes");

	Ok(())
}

/// The member count push rules compare includes the members the replay makes
/// joined.
///
/// The room holds Alice and Bob as indexed, so Bob's rule for three members
/// matches only when Dave's replayed join is counted.
#[tokio::test]
async fn counts_a_joining_member_for_push_rules() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!counted:localhost");
	let highlight = json!(["notify", { "set_tweak": "highlight" }]);

	room_with(services, room, alice(), &[bob()]).await?;
	services
		.users
		.create(dave(), Some("password"), None)
		.await?;

	put_member_count_rule(services, bob(), 3, &highlight).await?;

	let push = evaluated(services, room, &[(dave(), "join")]).await?;
	let highlighted = push
		.highlighted(room)
		.any(|(_, user)| user == bob());

	assert!(highlighted, "the rule for three members sees the joining member");

	Ok(())
}

/// Evaluates push for Alice's message using the replayed membership changes.
///
/// Each cell is a member event stored as an outlier, so reading them back
/// exercises the same read path as an incoming state's replay.
async fn evaluated(
	services: &Services,
	room: &RoomId,
	cells: &[(&UserId, &str)],
) -> Result<Push> {
	let stored = cells
		.iter()
		.map(|&(user_id, membership)| stored_member(services, room, user_id, membership));

	let added: CompressedState = try_join_all(stored).await?.into_iter().collect();
	let state = &services.state;
	let events = state.replay_events(&added).await?;
	let replay = state.prepare_replay(room, &events, None).await?;
	let joins = state.replay_joins(&replay, &events, None).await;
	let push = services
		.pusher
		.evaluate(&message(room, alice())?, empty(), Some(&joins))
		.await;

	Ok(push)
}

async fn stored_member(
	services: &Services,
	room: &RoomId,
	user_id: &UserId,
	membership: &str,
) -> Result<CompressedStateEvent> {
	let localpart = user_id.localpart();
	let state_key = user_id.as_str();
	let event_id = OwnedEventId::try_from(format!("${localpart}-{membership}:localhost"))?;
	let kind = StateEventType::RoomMember;
	let content = json!({ "membership": membership });
	let pdu = pdu_json(&event_id, room, user_id, &kind, &content);
	let pdu = with_state_key(pdu, state_key);

	store_outlier(services, &kind, state_key, &event_id, pdu).await
}

fn message(room: &RoomId, sender: &UserId) -> Result<PduEvent> {
	let content = json!({ "msgtype": "m.text", "body": "hello" });
	let pdu = pdu_json(event_id!("$message:localhost"), room, sender, "m.room.message", &content);

	from_value(pdu).map_err(Into::into)
}

fn carol() -> &'static UserId { user_id!("@carol:localhost") }

fn dave() -> &'static UserId { user_id!("@dave:localhost") }
