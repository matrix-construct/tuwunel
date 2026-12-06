use ruma::{events::room::member::MembershipState, room_id, user_id};
use tuwunel_core::{Result, config::Figment};

use crate::test_utils::{Append, fixture, invite_only, membership, sampled_at_write};

/// An invite queues its acceptance once its write commits.
///
/// The acceptance worker reads the invite back, so an acceptance queued ahead
/// of the write could find no invite and give up for good.
#[tokio::test]
async fn an_invite_queues_its_acceptance_after_its_write() -> Result {
	let config = Figment::new().merge(("rooms.invites.auto_accept", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!accepted:localhost");
	let (creator, alice) = (user_id!("@creator:localhost"), user_id!("@alice:localhost"));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator, &state_lock).await?;

	let (pdu, json) = services
		.timeline
		.build_pdu(membership(alice, MembershipState::Invite), creator, room, &state_lock)
		.await?;

	let shortstatehash = services.state.append_to_state(&pdu).await?;
	let accepting = services.membership.clone();
	let queued = move || accepting.queue.1.len();
	let append = Append {
		pdu: &pdu,
		json,
		shortstatehash,
		state_lock: &state_lock,
	};
	let at_write = sampled_at_write(services, append, queued).await?;

	assert_eq!(at_write, Some(0), "nothing queued by the invite's write");
	assert_eq!(services.membership.queue.1.len(), 1, "its acceptance queued after");

	Ok(())
}
