use ruma::{OwnedEventId, RoomId, event_id, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::room::state::resolution::StateMap;

use super::{damage_state, save_room_state};
use crate::{
	Services,
	rooms::{
		manifold::{At, tests::version_of},
		short::ShortStateHash,
	},
	test_utils::{fixture, full_state, missed, state_cell},
};

/// A saved state is its room's current version, stored once.
///
/// One state is saved with a state key that is a prefix of another, and an empty
/// one in a second room. Damage to the first leaves the other whole.
#[tokio::test]
async fn room_state_saves_as_a_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let custom = StateEventType::from("org.example.custom");
	let state = [
		state_cell(&StateEventType::RoomCreate, "", event_id!("$create")),
		state_cell(&StateEventType::RoomMember, "@alice:localhost", event_id!("$alice")),
		state_cell(&custom, "aa", event_id!("$long")),
		state_cell(&custom, "a", event_id!("$short")),
	]
	.into();

	let whole = saved(services, room_id!("!whole:localhost"), &state).await?;
	let empty = saved(services, room_id!("!empty:localhost"), &StateMap::new()).await?;

	assert_eq!(full_state(services, whole).await?, state, "the state as it was saved");

	damage_state(services, whole);

	let damaged = full_state(services, whole).await;

	assert!(missed(&damaged), "a damaged state still reads: {damaged:?}");
	assert_eq!(full_state(services, empty).await?, StateMap::new(), "the other room's state");

	Ok(())
}

/// Saves a state as a room's current one, and checks what is there.
///
/// The room points at the handle returned, a version of its chain. Saving the
/// state again returns the same one.
async fn saved(
	services: &Services,
	room_id: &RoomId,
	state: &StateMap<OwnedEventId>,
) -> Result<ShortStateHash> {
	let handle = save_room_state(services, room_id, state).await?;
	let again = save_room_state(services, room_id, state).await?;
	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let version = version_of(&services.manifold, handle).await?;

	assert_eq!(again, handle, "an equal state is saved once");
	assert_eq!(pointer, handle, "the room points at its state");
	assert_eq!(version.at, At::Chain(handle), "the state is a version of the room's chain");

	Ok(handle)
}
