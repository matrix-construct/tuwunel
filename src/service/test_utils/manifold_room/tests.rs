use futures::TryStreamExt;
use ruma::{OwnedEventId, user_id};
use tuwunel_core::Result;
use tuwunel_matrix::room::state::resolution::StateMap;

use super::{Room, Stored, manifold_fixture, manifold_state};
use crate::rooms::manifold::{At, tests::version_of};

/// The room's versions hold the cells listed for them.
///
/// They are read from the manifold itself, so the accessor's tests can go by the
/// list.
#[tokio::test]
async fn versions_hold_the_listed_cells() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let Room { room_id, versions, message, departure } = seeded;
	let [first, second, third] = versions;
	let places = [At::Chain(first), At::Chain(second), At::Side {
		group: third,
		position: third,
		anchor: first,
	}];

	for (index, (handle, at)) in versions.into_iter().zip(places).enumerate() {
		let version = version_of(&services.manifold, handle).await?;
		let cells: Vec<_> = services
			.manifold
			.version_full(&version)
			.try_collect()
			.await?;

		let cells = in_order(cells);
		let listed: StateMap<OwnedEventId> = manifold_state(index).collect();
		let expected = services
			.short
			.get_or_create_short_state(&listed)
			.await?;

		let holds = cells
			.iter()
			.map(|(key, shorteventid)| (key, *shorteventid))
			.eq(expected);

		assert_eq!(version.room_id, room_id, "{handle} is another room's version");
		assert_eq!(version.at, at, "{handle} sits elsewhere");
		assert_eq!(listed.len(), 7, "{handle}'s list lost a cell");
		assert!(holds, "{handle} does not hold the listed cells: {cells:?}");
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
		.state_get_id(second, &"m.room.member".into(), user_id!("@bob:localhost").as_str())
		.await?;

	assert_eq!(current, second, "the room's pointer does not name the second state");
	assert_eq!(before_message, first, "the message is not in the first state");
	assert_eq!(left, departure, "the second state does not hold Bob's leave");

	Ok(())
}

fn in_order(mut cells: Vec<Stored>) -> Vec<Stored> {
	cells.sort_unstable();
	cells
}
