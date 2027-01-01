//! Tests the comparisons of two states of one room.
//!
//! The expected answers come from the cells the room's states hold, written out
//! beside the fixture.

use futures::StreamExt;
use ruma::{EventId, OwnedEventId, event_id, events::StateEventType, room_id};
use tuwunel_core::{Result, utils::stream::Tools};
use tuwunel_matrix::{EventTypeExt, TypeStateKey, room::state::resolution::StateMap};

use crate::{
	rooms::state_accessor::Base,
	test_utils::{missed, mixed_fixture, mixed_state, store_unplaced_state},
};

type State = StateMap<OwnedEventId>;

#[tokio::test]
async fn deltas_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let manifold = mixed.manifold;
	let routes = [
		accessor.route(manifold[0]).await?,
		accessor.route(manifold[1]).await?,
		accessor.route(manifold[2]).await?,
	];

	let pairs: [(usize, usize, &[&str]); 4] = [
		(0, 1, &["$bob_leave", "$topic_b", "$name"]),
		(0, 2, &["$carol", "$topic_c", "$visibility_c"]),
		(2, 1, &["$bob_leave", "$visibility", "$topic_b", "$name", "$short"]),
		(1, 0, &["$bob", "$topic_a", "$long"]),
	];

	for (from, to, changed) in pairs {
		let cells: State = mixed_state(to)
			.filter(|(_, event_id)| changed.contains(&event_id.as_str()))
			.collect();

		assert_eq!(cells.len(), changed.len(), "state {to} lacks a cell of {changed:?}");

		let expected: Vec<_> = services
			.short
			.get_or_create_short_state(&cells)
			.await?
			.map(|(key, shorteventid)| (key.clone(), shorteventid))
			.collect();

		let on_routes = (Base::from(&routes[from]), Base::from(&routes[to]));
		let routed_additions: Vec<_> = accessor
			.state_added_keyed(on_routes)
			.collect_sorted()
			.await;

		let added: Vec<_> = accessor
			.state_added_keyed((manifold[from], manifold[to]))
			.collect_sorted()
			.await;

		assert_eq!(routed_additions, expected, "state {to} beside state {from}, by their routes");
		assert_eq!(added, expected, "state {to} beside state {from}");
	}

	let unplaced = store_unplaced_state(services, room_id!("!unplaced:localhost")).await?;

	// Asked directly, as a debug build panics on an error the best-effort read drops.
	for (from, to) in [(unplaced, manifold[1]), (manifold[0], unplaced)] {
		let added = accessor
			.added_between(from.into(), to.into())
			.await
			.map(drop);

		assert!(missed(&added), "{to} beside {from}, one of which has no version: {added:?}");
	}

	let itself = accessor
		.state_added_keyed((manifold[1], manifold[1]))
		.count();

	let changes = accessor
		.state_added_keyed((manifold[0], manifold[1]))
		.count();

	let itself = accessor.resolutions(itself).await;
	let changes = accessor.resolutions(changes).await;

	assert_eq!(itself, (0, 0), "a state beside itself is not resolved, and adds nothing");
	assert_eq!(changes, (2, 3), "two handles are resolved once each");

	Ok(())
}

/// A state equals the map of its own entries and no other.
///
/// The maps that differ from the second state change one entry, add one or lack
/// one. Without the last entry, or with one after it, a map agrees with the state
/// as far as the shorter goes, and only their lengths differ. A handle without a
/// version is an error, not a state that differs.
#[tokio::test]
async fn state_equals_routes_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;

	for of in 0..mixed.manifold.len() {
		let state = mixed_state(of).collect();

		for (at, manifold) in mixed.manifold.into_iter().enumerate() {
			let equal = accessor.state_equals(manifold, &state).await?;

			assert_eq!(equal, of == at, "the entries of state {of} beside state {at}");
		}
	}

	let member = &StateEventType::RoomMember;
	let second: State = mixed_state(1).collect();
	let with =
		|user_id, event_id| with_entry(second.clone(), member.with_state_key(user_id), event_id);

	let last = StateEventType::from("org.example.cell").with_state_key("b");
	let others = [
		("a changed entry", with("@alice:localhost", event_id!("$another"))),
		("a further entry", with("@carol:localhost", event_id!("$carol"))),
		("a further last entry", with_entry(second.clone(), last, event_id!("$short"))),
		("a missing entry", second.clone().into_iter().skip(1).collect()),
		("a missing last entry", second.clone().into_iter().rev().skip(1).collect()),
	];

	for (difference, state) in &others {
		let equal = accessor
			.state_equals(mixed.manifold[1], state)
			.await?;

		assert!(!equal, "{difference} is no difference");
	}

	let unplaced = store_unplaced_state(services, room_id!("!unplaced:localhost")).await?;
	let compared = accessor.state_equals(unplaced, &second).await;

	assert!(missed(&compared), "a handle without a version is compared: {compared:?}");

	Ok(())
}

fn with_entry(mut state: State, key: TypeStateKey, event_id: &EventId) -> State {
	state.insert(key, event_id.to_owned());
	state
}
