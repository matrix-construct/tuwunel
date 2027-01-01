use futures::TryStreamExt;
use ruma::{OwnedEventId, event_id};
use tuwunel_core::{Result, at, itertools::Itertools, ref_at};
use tuwunel_matrix::TypeStateKey;

use crate::test_utils::{manifold_fixture, manifold_state, unmap_event};

type KeyedIds = Vec<(TypeStateKey, OwnedEventId)>;

/// The complete keyed read gives each cell its own event.
///
/// The expected pairs are written out, so a key paired with another cell's event
/// shows.
#[tokio::test]
async fn pairs_each_cell_with_its_event() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let accessor = &fixture.services.state_accessor;

	for (index, handle) in seeded.versions.into_iter().enumerate() {
		let version = &accessor.route(handle).await?;
		let expected = sorted(manifold_state(index));
		let order: Vec<_> = accessor
			.state_full_keyed(handle)
			.map_ok(at!(0))
			.try_collect()
			.await?;

		let (resolved, by_handle) = accessor
			.resolutions(accessor.state_full_keyed_complete(handle))
			.await;

		let by_handle = by_handle.expect("the version reads whole");
		let by_version = accessor
			.state_full_keyed_complete(version)
			.await?;

		let keys = by_handle.iter().map(ref_at!(0));

		assert!(keys.eq(&order), "the read of {handle} is reordered");
		assert_eq!(resolved, 1, "the read of {handle} resolves it once");
		assert_eq!(by_version, by_handle, "the state by the version of {handle}");
		assert_eq!(sorted(by_handle), expected, "the state at {handle}");
	}

	Ok(())
}

#[tokio::test]
async fn refuses_an_event_that_does_not_resolve() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;

	unmap_event(services, event_id!("$topic_a")).await?;

	let read = services
		.state_accessor
		.state_full_keyed_complete(seeded.versions[0])
		.await;

	assert!(read.is_err(), "the first state answered without its topic: {read:?}");

	Ok(())
}

fn sorted(entries: impl IntoIterator<Item = (TypeStateKey, OwnedEventId)>) -> KeyedIds {
	entries.into_iter().sorted_unstable().collect()
}
