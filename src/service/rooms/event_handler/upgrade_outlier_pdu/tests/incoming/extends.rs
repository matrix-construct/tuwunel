//! A state event in order extends the room's state without resolution.
//!
//! Resolving such an event against the state it extends can hand its cell back to
//! the event it replaced.

use futures::TryFutureExt;
use ruma::{OwnedEventId, RoomVersionId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::room::state::resolution::StateMap;

use super::{bob, created, join_rules, message, remote};
use crate::test_utils::{fixture, receive, remote_key, remote_signed, timeline_room};

/// Join rules that follow the room's state keep their cell when the room has
/// since come back to that state in another version.
///
/// The room's state is forced to one without join rules, then back, so the
/// message the event follows was sent on an earlier version than the room's. The
/// event is dated before the rules it replaces, which a resolution of the two
/// would keep.
#[tokio::test]
async fn a_state_event_extends_an_equal_state_in_another_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!versions:remote.example");
	let key = remote_key(services, remote())?;
	let sign = |event| remote_signed(remote(), &key, &RoomVersionId::V11, event);
	let [create, creator_join, public] = created(&sign, room)?;
	let creator_auth = [&create.0, &creator_join.0];
	let sent = sign(message(room, bob(), &public.0, &creator_auth, (4, 4)))?;
	let invite = sign(join_rules(room, "invite", &sent.0, creator_auth, (5, 2)))?;
	let invite_id = invite.0.clone();

	timeline_room(services, room, [create, creator_join, public, sent]).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let sent_on = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let state: StateMap<OwnedEventId> = services
		.state_accessor
		.state_full_keyed_complete(sent_on)
		.map_ok(|entries| entries.into_iter().collect())
		.await?;

	let unruled = state
		.iter()
		.filter(|((kind, _), _)| kind.ne(&StateEventType::RoomJoinRules))
		.map(|(key, event_id)| (key.clone(), event_id.clone()))
		.collect();

	for state in [&unruled, &state] {
		services
			.state
			.force_state(room, state, &state_lock)
			.await?;
	}

	let forced = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	assert_ne!(forced, sent_on, "the room is still on the message's version");

	drop(state_lock);
	receive(services, remote(), room, invite).await?;

	let rules = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomJoinRules, "")
		.await?;

	assert_eq!(rules, invite_id, "the join rules it replaced kept their cell");

	Ok(())
}
