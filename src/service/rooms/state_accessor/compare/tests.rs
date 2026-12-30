//! Tests the comparisons of two states, whichever store holds each.
//!
//! The room holds each of its states both as a legacy snapshot and as a manifold
//! version, so a comparison of two states has one answer however each of them is
//! stored.

use futures::{StreamExt, TryFutureExt};
use ruma::{EventId, OwnedEventId, event_id, events::StateEventType};
use tuwunel_core::{Result, utils::stream::Tools};
use tuwunel_matrix::{EventTypeExt, TypeStateKey, room::state::resolution::StateMap};

use crate::{
	Services,
	rooms::{short::ShortStateHash, state_accessor::Base},
	test_utils::{mixed_fixture, unmap_key},
};

type State = StateMap<OwnedEventId>;

#[tokio::test]
async fn deltas_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let accessor = &fixture.services.state_accessor;
	let (legacy, manifold) = (mixed.legacy, mixed.manifold);
	let routes = [
		accessor.route(manifold[0]).await?,
		accessor.route(manifold[1]).await?,
		accessor.route(manifold[2]).await?,
	];

	for (from, to, changed) in [(0, 1, 3), (0, 2, 3), (2, 1, 5), (1, 0, 3)] {
		let expected: Vec<_> = accessor
			.state_added_keyed((legacy[from], legacy[to]))
			.collect_sorted()
			.await;

		let on_routes = (Base::from(&routes[from]), Base::from(&routes[to]));
		let routed_additions: Vec<_> = accessor
			.state_added_keyed(on_routes)
			.collect_sorted()
			.await;

		let handle_pairs = [
			(manifold[from], manifold[to]),
			(legacy[from], manifold[to]),
			(manifold[from], legacy[to]),
		];

		assert_eq!(expected.len(), changed, "state {to} beside state {from}: {expected:?}");
		assert_eq!(routed_additions, expected, "state {to} beside state {from}, by their routes");

		for pair in handle_pairs {
			let added: Vec<_> = accessor
				.state_added_keyed(pair)
				.collect_sorted()
				.await;

			assert_eq!(added, expected, "state {to} beside state {from}, as {pair:?}");
		}
	}

	let twins: Vec<_> = accessor
		.state_added_keyed((legacy[1], manifold[1]))
		.collect_sorted()
		.await;

	let itself = accessor
		.state_added_keyed((legacy[1], legacy[1]))
		.count();

	let changes = accessor
		.state_added_keyed((manifold[0], manifold[1]))
		.count();

	let itself = accessor.resolutions(itself).await;
	let changes = accessor.resolutions(changes).await;

	assert_eq!(twins, [], "equal states on two stores differ in nothing");
	assert_eq!(itself, (0, 0), "a state beside itself is not resolved, and adds nothing");
	assert_eq!(changes, (2, 3), "two handles are resolved once each");

	Ok(())
}

/// A state equals the map of its own entries and no other, on either store.
///
/// The maps that differ from the second state change one entry, add one or lack
/// one. A legacy snapshot's keys are read back through the dictionary, so a key
/// that does not resolve is an error there; a version holds its keys itself.
#[tokio::test]
async fn state_equals_routes_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let pairs = || mixed.legacy.into_iter().zip(mixed.manifold);

	for (of, (snapshot, _)) in pairs().enumerate() {
		let state = state_map(services, snapshot).await?;

		for (at, (legacy, manifold)) in pairs().enumerate() {
			let equal = accessor.state_equals(legacy, &state).await?;
			let equal_on_manifold = accessor.state_equals(manifold, &state).await?;

			assert_eq!(equal, of == at, "the entries of state {of} beside state {at}");
			assert_eq!(equal_on_manifold, of == at, "state {of} beside state {at}, a version");
		}
	}

	let member = &StateEventType::RoomMember;
	let second = state_map(services, mixed.legacy[1]).await?;
	let with =
		|user_id, event_id| with_entry(second.clone(), member.with_state_key(user_id), event_id);

	let others = [
		("a changed entry", with("@alice:localhost", event_id!("$another"))),
		("a further entry", with("@carol:localhost", event_id!("$carol"))),
		("a missing entry", second.clone().into_iter().skip(1).collect()),
	];

	for (difference, state) in &others {
		for handle in [mixed.legacy[1], mixed.manifold[1]] {
			let equal = accessor.state_equals(handle, state).await?;

			assert!(!equal, "{difference} is no difference beside {handle}");
		}
	}

	unmap_key(services, member, "@alice:localhost").await?;

	let by_snapshot = accessor
		.state_equals(mixed.legacy[1], &second)
		.await;

	let by_version = accessor
		.state_equals(mixed.manifold[1], &second)
		.await?;

	assert!(by_snapshot.is_err(), "a snapshot's key that does not resolve is no answer");
	assert!(by_version, "a version resolves none of the keys it compares");

	Ok(())
}

/// A snapshot that names one key twice equals no map, not even the one its
/// entries make.
///
/// Bob's short key is made to read back as Alice's key, so the map keeps one of
/// the two entries.
#[tokio::test]
async fn a_state_naming_a_key_twice_equals_no_map() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let short_of = async |user_id| {
		services
			.short
			.get_shortstatekey(&StateEventType::RoomMember, user_id)
			.map_ok(u64::to_be_bytes)
			.await
	};

	let (alice, bob) = (short_of("@alice:localhost").await?, short_of("@bob:localhost").await?);
	let names = &services.db["shortstatekey_statekey"];
	let name = names.get_blocking(&alice)?;

	names.insert(&bob, &name);

	let snapshot = mixed.legacy[1];
	let accessor = &services.state_accessor;
	let entries = accessor
		.state_full_keyed_complete(snapshot)
		.await?;

	let state = state_map(services, snapshot).await?;
	let equal = accessor.state_equals(snapshot, &state).await?;

	assert_eq!(entries.len(), state.len().saturating_add(1), "no key is named twice");
	assert!(!equal, "the two entries of one key compare as one");

	Ok(())
}

async fn state_map(services: &Services, shortstatehash: ShortStateHash) -> Result<State> {
	services
		.state_accessor
		.state_full_keyed_complete(shortstatehash)
		.map_ok(|entries| entries.into_iter().collect())
		.await
}

fn with_entry(mut state: State, key: TypeStateKey, event_id: &EventId) -> State {
	state.insert(key, event_id.to_owned());
	state
}
