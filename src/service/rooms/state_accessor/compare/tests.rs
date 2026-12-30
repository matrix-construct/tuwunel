//! Tests the comparisons of two states, whichever store holds each.
//!
//! The room holds each of its states both as a legacy snapshot and as a manifold
//! version, so a comparison of two states has one answer however each of them is
//! stored.

use futures::{StreamExt, TryFutureExt};
use ruma::{event_id, events::StateEventType};
use tuwunel_core::{Result, utils::stream::Tools};

use crate::{
	rooms::state_accessor::Base,
	test_utils::{compress_state, mixed_fixture, unmap_key},
};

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

#[tokio::test]
async fn state_equals_routes_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let pairs = || mixed.legacy.into_iter().zip(mixed.manifold);
	let compressed = |shortstatehash| {
		services
			.state_compressor
			.load_shortstatehash_info(shortstatehash)
			.map_ok(|layers| layers.last().expect("a layer").full_state.clone())
	};

	for (of, (snapshot, _)) in pairs().enumerate() {
		let state = compressed(snapshot).await?;

		for (at, (legacy, manifold)) in pairs().enumerate() {
			let equal = accessor.state_equals(legacy, &state).await?;
			let equal_on_manifold = accessor.state_equals(manifold, &state).await?;

			assert_eq!(equal, of == at, "the entries of state {of} beside state {at}");
			assert_eq!(equal_on_manifold, of == at, "state {of} beside state {at}, a version");
		}
	}

	let second = compressed(mixed.legacy[1]).await?;
	let third = compressed(mixed.legacy[2]).await?;

	// This cell sorts last, so the shorter side is a proper prefix of the longer.
	let custom = &StateEventType::from("org.example.cell");
	let last = compress_state(services, custom, "a", event_id!("$short")).await;
	let one_less = second
		.iter()
		.copied()
		.filter(|entry| *entry != last)
		.collect();

	let one_more = third.iter().copied().chain([last]).collect();
	let shorter = accessor
		.state_equals(mixed.manifold[1], &one_less)
		.await?;

	let longer = accessor
		.state_equals(mixed.manifold[2], &one_more)
		.await?;

	assert!(!shorter, "the entries lack the version's last cell");
	assert!(!longer, "the version lacks the entries' last cell");

	let member = &StateEventType::RoomMember;
	let carol = compress_state(services, member, "@carol:localhost", event_id!("$carol")).await;
	let one_more = second.iter().copied().chain([carol]).collect();

	unmap_key(services, member, "@carol:localhost").await?;

	let padded = accessor
		.state_equals(mixed.manifold[1], &one_more)
		.await?;

	assert!(!padded, "a further entry is one too many, though its key does not resolve");

	unmap_key(services, member, "@alice:localhost").await?;

	let by_short_key = accessor
		.state_equals(mixed.legacy[1], &second)
		.await?;

	let by_logical_key = accessor
		.state_equals(mixed.manifold[1], &second)
		.await?;

	assert!(by_short_key, "a snapshot resolves none of the keys it compares");
	assert!(!by_logical_key, "an entry whose key does not resolve is not the version's");

	Ok(())
}
