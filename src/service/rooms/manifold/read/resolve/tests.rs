use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment};

use crate::{
	rooms::manifold::{
		At, Version,
		tests::{
			oracle::{Oracle, TYPES, set},
			rows::store,
		},
	},
	test_utils::{failed_read, fixture},
};

const MEMBER: &str = TYPES[0];
const UNKNOWN_TAG: u8 = 0x02;

#[tokio::test]
async fn handles_resolve_to_their_versions() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!h:x");

	store(manifold, &versions(room_id))?;

	let side = |group, position, anchor| At::Side { group, position, anchor };
	let cases = [
		(500, At::Chain(500), "a chain version sits at its position"),
		(502, side(502, 502, 500), "a group's first version gives the group its id"),
		(504, side(502, 504, 500), "a continuation keeps its group's id"),
		(506, side(506, 506, 500), "a copy starts a group at its source's anchor"),
		(508, At::Chain(508), "a later chain version sits at its position"),
		(510, side(510, 510, 508), "a one-version group over the later chain version"),
	];

	for (handle, at, case) in cases {
		let version = Version { room_id: room_id.to_owned(), at };

		assert_eq!(manifold.resolve(handle).await?, Some(version), "{case}");
	}

	let missing = manifold.resolve(999).await;

	assert!(matches!(missing, Ok(None)), "a handle with no meta row is a miss: {missing:?}");

	let unknown = [&[UNKNOWN_TAG], room_id.as_bytes()].concat();

	manifold
		.db
		.shortstatehash_statemeta
		.insert(&998_u64.to_be_bytes(), unknown);

	let error = manifold
		.resolve(998)
		.await
		.expect_err("a meta row with an unknown tag fails the resolution");

	assert!(!error.is_not_found(), "the damage is never a miss: {error}");

	manifold.meta_read.fail();

	let error = manifold
		.resolve(500)
		.await
		.expect_err("a failed meta get fails the resolution");

	assert_eq!(error.to_string(), failed_read().to_string(), "the read's own error");

	Ok(())
}

#[test]
fn the_anchor_is_the_chain_position() {
	assert_eq!(At::Chain(5).anchor(), 5, "a chain version reads at its own position");
	assert_eq!(
		At::Side { group: 7, position: 9, anchor: 3 }.anchor(),
		3,
		"a side version reads its unchanged cells at its anchor",
	);
}

/// Builds two chain versions and the side versions over them.
fn versions(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(500, &[set(MEMBER, "a", 1)]);
	oracle.side(502, 500, &[set(MEMBER, "b", 2)]);
	oracle.side(504, 502, &[set(MEMBER, "c", 3)]);
	oracle.side(506, 502, &[set(MEMBER, "d", 4)]);
	oracle.chain(508, &[set(MEMBER, "a", 5)]);
	oracle.side(510, 508, &[set(MEMBER, "b", 6)]);
	oracle
}
