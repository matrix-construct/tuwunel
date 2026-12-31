use std::sync::Arc;

use futures::{StreamExt, TryFutureExt};
use ruma::{OwnedEventId, RoomId, event_id, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, utils::IterStream};
use tuwunel_matrix::{EventTypeExt, room::state::resolution::StateMap};

use super::{Store, damage_state, save_room_state_in};
use crate::{
	Services,
	rooms::{
		manifold::At, short::ShortStateHash, state_compressor::CompressedState, timeline::Mapped,
	},
	test_utils::{compress_state, fixture},
};

/// Either store holds a saved state whole, under the handle its room points at.
///
/// One state is saved in a room of each store, one of its state keys a prefix
/// of another, and an empty one in a third room. Damage to one room's state
/// leaves the others' whole.
#[tokio::test]
async fn room_state_saves_to_either_store() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let custom = StateEventType::from("org.example.custom");
	let cells = [
		(StateEventType::RoomCreate, "", event_id!("$create")),
		(StateEventType::RoomMember, "@alice:localhost", event_id!("$alice")),
		(custom.clone(), "aa", event_id!("$long")),
		(custom, "a", event_id!("$short")),
	];

	let state: CompressedState = cells
		.iter()
		.stream()
		.then(|(kind, state_key, event_id)| compress_state(services, kind, state_key, event_id))
		.collect()
		.await;

	let expected: StateMap<OwnedEventId> = cells
		.iter()
		.map(|&(ref kind, state_key, event_id)| {
			(kind.with_state_key(state_key), event_id.to_owned())
		})
		.collect();

	let state = Arc::new(state);
	let empty = StateMap::new();
	let legacy_room = room_id!("!legacy:localhost");
	let chain_room = room_id!("!chain:localhost");
	let empty_room = room_id!("!empty:localhost");
	let snapshot = saved(services, Store::Legacy, legacy_room, &state, &expected).await?;
	let version = saved(services, Store::Manifold, chain_room, &state, &expected).await?;
	let first = saved(services, Store::Manifold, empty_room, &Arc::default(), &empty).await?;

	damage_state(services, snapshot).await?;

	let damaged = services
		.state_accessor
		.room_state_checked(legacy_room)
		.await?;

	assert!(matches!(damaged, Mapped::Damaged), "the snapshot is damaged");
	assert_eq!(whole(services, version).await?, expected, "and the version is not");

	damage_state(services, version).await?;

	assert!(whole(services, version).await.is_err(), "the version is damaged");
	assert_eq!(whole(services, first).await?, empty, "and the empty one is not");

	Ok(())
}

/// Saves a state as a room's current one in `store`, and checks what is there.
///
/// The room points at the handle returned, which reads as `expected` and is in
/// that store alone. Saving the state again returns the same one.
async fn saved(
	services: &Services,
	store: Store,
	room_id: &RoomId,
	state: &Arc<CompressedState>,
	expected: &StateMap<OwnedEventId>,
) -> Result<ShortStateHash> {
	let handle = save_room_state_in(services, store, room_id, state.clone()).await?;
	let again = save_room_state_in(services, store, room_id, state.clone()).await?;
	let placed = store
		.eq(&Store::Manifold)
		.then_some(At::Chain(handle));

	let pointer = services
		.state
		.get_room_shortstatehash(room_id)
		.await?;

	let at = services
		.manifold
		.resolve(handle)
		.map_ok(|version| version.map(|version| version.at))
		.await?;

	assert_eq!(again, handle, "{store:?}: an equal state is saved once");
	assert_eq!(pointer, handle, "{store:?}: the room points at its state");
	assert_eq!(at, placed, "{store:?}: the state is in its store alone");
	assert_eq!(&whole(services, handle).await?, expected, "{store:?}: the state is whole");

	Ok(handle)
}

async fn whole(
	services: &Services,
	shortstatehash: ShortStateHash,
) -> Result<StateMap<OwnedEventId>> {
	services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.map_ok(|entries| entries.into_iter().collect())
		.await
}
