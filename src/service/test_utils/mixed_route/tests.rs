use futures::{StreamExt, TryStreamExt};
use ruma::user_id;
use tuwunel_core::{
	Result,
	itertools::Itertools,
	utils::{IterStream, stream::TryTools},
};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

use super::{Mixed, mixed_fixture};
use crate::{
	Services,
	rooms::{
		manifold::{At, tests::version_of},
		short::ShortStateHash,
	},
};

type Cells = Vec<(TypeStateKey, ShortEventId)>;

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

	let [first, second, third] = manifold;
	let places = [At::Chain(first), At::Chain(second), At::Side {
		group: third,
		position: third,
		anchor: first,
	}];

	for ((legacy, manifold), at) in legacy.into_iter().zip(manifold).zip(places) {
		let version = version_of(&services.manifold, manifold).await?;
		let unrouted = services.manifold.resolve(legacy).await?;
		let snapshot = snapshot_cells(services, legacy).await?;
		let cells: Vec<_> = services
			.manifold
			.version_full(&version)
			.try_collect()
			.await?;

		assert_eq!(unrouted, None, "the snapshot {legacy} has a meta row");
		assert_eq!(version.room_id, room_id, "{manifold} is another room's version");
		assert_eq!(version.at, at, "{manifold} sits elsewhere");
		assert_eq!(snapshot.len(), 7, "the snapshot {legacy} lost a cell");
		assert_eq!(sorted(cells), snapshot, "{manifold} is not the state of {legacy}");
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
		.state_get_id(legacy[1], &"m.room.member".into(), user_id!("@bob:localhost").as_str())
		.await?;

	assert_eq!(current, legacy[1], "the room's pointer is not the second snapshot");
	assert_eq!(before_message, legacy[0], "the message is not in the first state");
	assert_eq!(left, departure, "the second state does not hold Bob's leave");

	Ok(())
}

async fn snapshot_cells(services: &Services, shortstatehash: ShortStateHash) -> Result<Cells> {
	let (keys, events): (Vec<_>, Vec<_>) = services
		.state_accessor
		.state_full_shortids(shortstatehash)
		.try_unzip()
		.await?;

	services
		.short
		.multi_get_statekey_from_short(keys.into_iter().stream())
		.zip(events.into_iter().stream())
		.map(|(key, event)| key.map(|key| (key, event)))
		.try_collect()
		.await
		.map(sorted)
}

fn sorted(cells: Cells) -> Cells { cells.into_iter().sorted().collect() }
