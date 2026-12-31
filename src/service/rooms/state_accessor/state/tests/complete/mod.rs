use futures::TryStreamExt;
use ruma::{OwnedEventId, event_id, events::StateEventType};
use tuwunel_core::{Result, at, itertools::Itertools};
use tuwunel_matrix::TypeStateKey;

use crate::test_utils::{mixed_fixture, mixed_state, unmap_event, unmap_key};

type KeyedIds = Vec<(TypeStateKey, OwnedEventId)>;

/// The complete keyed read gives each cell its own event.
///
/// The expected pairs are written out, so a key paired with another cell's event
/// shows.
#[tokio::test]
async fn pairs_each_cell_with_its_event() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let accessor = &fixture.services.state_accessor;

	for (index, manifold) in mixed.manifold.into_iter().enumerate() {
		let route = &accessor.route(manifold).await?;
		let expected = sorted(mixed_state(index));
		let order: Vec<_> = accessor
			.state_full_keyed(manifold)
			.map_ok(at!(0))
			.try_collect()
			.await?;

		let (resolved, by_handle) = accessor
			.resolutions(accessor.state_full_keyed_complete(manifold))
			.await;

		let by_handle = by_handle.expect("the version reads whole");
		let by_route = accessor.state_full_keyed_complete(route).await?;
		let keys = by_handle.iter().map(|(key, _)| Some(key));

		assert!(keys.eq(order.iter().map(Option::as_ref)), "the read of {manifold} is reordered");
		assert_eq!(resolved, 1, "the read of {manifold} resolves it once");
		assert_eq!(by_route, by_handle, "the state on the route of {manifold}");
		assert_eq!(sorted(by_handle), expected, "the state at {manifold}");
	}

	Ok(())
}

#[tokio::test]
async fn refuses_an_event_that_does_not_resolve() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;

	unmap_event(services, event_id!("$topic_a")).await?;

	let read = services
		.state_accessor
		.state_full_keyed_complete(mixed.manifold[0])
		.await;

	assert!(read.is_err(), "the first state answered without its topic: {read:?}");

	Ok(())
}

/// A legacy key that does not resolve fails the complete read, naming its event.
///
/// The manifold stores its keys as text, so the same state there reads whole.
#[tokio::test]
async fn refuses_a_key_that_does_not_resolve() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let shorteventid = services
		.short
		.get_shorteventid(event_id!("$short"))
		.await?;

	unmap_key(services, &StateEventType::from("org.example.cell"), "a").await?;

	let refused = accessor
		.state_full_keyed_complete(mixed.legacy[0])
		.await
		.expect_err("a state with an unresolved key is not complete");

	let manifold = accessor
		.state_full_keyed_complete(mixed.manifold[0])
		.await?;

	let named = refused
		.to_string()
		.contains(&format!("short event {shorteventid} "));

	assert!(named, "the error does not name the key's event: {refused}");
	assert_eq!(manifold.len(), 7, "the manifold's state needs no key mapping: {manifold:?}");

	Ok(())
}

fn sorted(entries: impl IntoIterator<Item = (TypeStateKey, OwnedEventId)>) -> KeyedIds {
	entries.into_iter().sorted_unstable().collect()
}
