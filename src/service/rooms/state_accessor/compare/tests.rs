//! Tests the comparisons of two states, whichever store holds each.
//!
//! The room holds each of its states both as a legacy snapshot and as a manifold
//! version, so a comparison of two states has one answer however each of them is
//! stored.

use futures::StreamExt;
use tuwunel_core::{Result, utils::stream::Tools};

use crate::{rooms::state_accessor::Base, test_utils::mixed_fixture};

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
