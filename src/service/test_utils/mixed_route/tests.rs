use futures::TryStreamExt;
use ruma::user_id;
use tuwunel_core::Result;

use super::{Mixed, mixed_fixture};
use crate::{
	migrations::manifold::legacy::{Cells, Legacy},
	rooms::manifold::{At, tests::version_of},
};

#[tokio::test]
async fn pairs_hold_equal_states() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let Mixed {
		room_id,
		legacy,
		manifold,
		message,
		departure,
	} = mixed;

	let store = Legacy::open(services).await?;
	let [first, second, third] = manifold;
	let places = [At::Chain(first), At::Chain(second), At::Side {
		group: third,
		position: third,
		anchor: first,
	}];

	for ((legacy, manifold), at) in legacy.into_iter().zip(manifold).zip(places) {
		let version = version_of(&services.manifold, manifold).await?;
		let unrouted = services.manifold.resolve(legacy).await?;
		let snapshot = store.full_state(legacy).await?.state;
		let cells: Cells = services
			.manifold
			.version_full(&version)
			.try_collect()
			.await?;

		assert_eq!(unrouted, None, "the snapshot {legacy} has a meta row");
		assert_eq!(version.room_id, room_id, "{manifold} is another room's version");
		assert_eq!(version.at, at, "{manifold} sits elsewhere");
		assert_eq!(cells.len(), 7, "{manifold} lost a cell");
		assert_eq!(snapshot, Some(cells), "{manifold} is not the state of {legacy}");
	}

	let current = services
		.state
		.get_room_shortstatehash(&room_id)
		.await?;

	let before_message = services
		.state
		.pdu_shortstatehash(&message)
		.await?;

	let left = services
		.state_accessor
		.state_get_id(manifold[1], &"m.room.member".into(), user_id!("@bob:localhost").as_str())
		.await?;

	assert_eq!(current, legacy[1], "the room's pointer is not the second snapshot");
	assert_eq!(before_message, legacy[0], "the message is not in the first state");
	assert_eq!(left, departure, "the second state does not hold Bob's leave");

	Ok(())
}
