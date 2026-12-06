use ruma::{events::room::member::MembershipState, room_id, user_id};
use tuwunel_core::{Result, config::Figment};

use super::{SECRET, URL};
use crate::test_utils::{Append, fixture, invite, membership, sampled_at_write};

/// A departure queues its LiveKit kick once its write commits.
///
/// The kick reads the membership back and leaves a joined user alone, so a
/// kick queued ahead of the write could find the user still joined and kick
/// nobody.
#[tokio::test]
async fn a_leave_queues_its_kick_after_its_write() -> Result {
	let config = Figment::new()
		.merge(("livekit.url", URL))
		.merge(("livekit.api_key", "livekit-test-key"))
		.merge(("livekit.api_secret", SECRET));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!called:localhost");
	let (creator, alice) = (user_id!("@creator:localhost"), user_id!("@alice:localhost"));

	invite(services, room, creator, alice).await?;

	let state_lock = services.state.mutex.lock(room).await;

	services
		.timeline
		.build_and_append_pdu(membership(alice, MembershipState::Join), alice, room, &state_lock)
		.await?;

	// A token issued in the room, so the departure has a participant to kick.
	services.db["roomuserid_lkparticipant"].put_raw((room, alice, "room", "alice", "1"), b"");

	let (pdu, json) = services
		.timeline
		.build_pdu(membership(alice, MembershipState::Leave), alice, room, &state_lock)
		.await?;

	let shortstatehash = services.state.append_to_state(&pdu).await?;
	let livekit = services.livekit.clone();
	let queued = move || livekit.departures.1.len();
	let append = Append {
		pdu: &pdu,
		json,
		shortstatehash,
		state_lock: &state_lock,
	};
	let at_write = sampled_at_write(services, append, queued).await?;

	assert_eq!(at_write, Some(0), "nothing queued by the leave's write");
	assert_eq!(services.livekit.departures.1.len(), 1, "its kick queued after");

	Ok(())
}
