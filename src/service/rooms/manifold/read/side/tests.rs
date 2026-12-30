use futures::TryStreamExt;
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::StateKey;

use crate::{
	rooms::manifold::{
		key::{GroupRunPrefix, Position, SideKey, encode_cell},
		meta::Kind,
		tests::{
			collected, damage_checked,
			oracle::{Oracle, STATE_KEYS, TYPES, cell, set, unset},
			reads_match,
			rows::store,
			type_at, version_of,
		},
	},
	test_utils::fixture,
};

const MEMBER: &str = TYPES[0];
const MEMBER_X: &str = TYPES[1];

// The cells the fixed versions are read at, set or not.
const CELLS: [(&str, &str); 9] = [
	(MEMBER, "a"),
	(MEMBER, "aa"),
	(MEMBER, "b"),
	(MEMBER, "c"),
	(MEMBER, "d"),
	(MEMBER, "e"),
	(MEMBER, "f"),
	(MEMBER, ""),
	(MEMBER_X, "a"),
];

#[tokio::test]
async fn side_versions_overlay_their_groups() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let oracle = overlays(room_id!("!s:x"));

	store(manifold, &oracle)?;

	let point_cases = [
		(604, (MEMBER, "a"), Some(1), "604 reads its anchor 600, not the chain's tail"),
		(604, (MEMBER, "c"), None, "604's empty group row hides its anchor's cell"),
		(604, (MEMBER, "b"), Some(10), "604 reads its group at 604, not its tail"),
		(610, (MEMBER, "d"), None, "610 hides a cell its group set before it"),
		(612, (MEMBER, "a"), None, "612 hides a cell its anchor holds"),
	];

	for (handle, (kind, state_key), expected, message) in point_cases {
		let version = version_of(manifold, handle).await?;
		let read = manifold
			.version_get(&version, &StateEventType::from(kind), state_key)
			.await?;

		assert_eq!(read, expected, "{message}");
	}

	let state_keys: Vec<_> = type_at(manifold, 606, MEMBER)
		.await?
		.map_ok(|(state_key, _)| state_key)
		.try_collect()
		.await?;

	let in_stored_order = ["aa", "a", "b", "d", "e", ""].map(StateKey::from);

	assert_eq!(
		state_keys, in_stored_order,
		"606 merges its group's cells among its anchor's in stored order",
	);

	for handle in oracle.handles() {
		reads_match(manifold, &oracle, handle, CELLS).await?;
	}

	Ok(())
}

#[tokio::test]
async fn side_reads_match_random_histories() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let histories = [
		Oracle::random(room_id!("!r:x"), 2001, 3, 160),
		Oracle::random(room_id!("!q:x"), 2002, 4, 160),
	];

	histories
		.iter()
		.try_for_each(|oracle| store(manifold, oracle))?;

	for oracle in &histories {
		let branched = oracle
			.handles()
			.any(|handle| oracle.kind(handle) != Kind::Chain);

		assert!(branched, "{}'s history holds side versions", oracle.room_id());

		for handle in oracle.handles() {
			let cells = TYPES.into_iter().cartesian_product(STATE_KEYS);

			reads_match(manifold, oracle, handle, cells).await?;
		}
	}

	Ok(())
}

#[tokio::test]
async fn damaged_group_rows_read_as_errors() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!d:x");
	let damaged: SideKey<'_> = (room_id, 902, MEMBER, "c", Position(902));

	store(manifold, &damaged_group(room_id))?;
	manifold
		.db
		.roomgroupcellposition_shorteventid
		.insert(&serialize_key(damaged)?, [0_u8; 3]);

	let version = version_of(manifold, 902).await?;
	let member = StateEventType::from(MEMBER);

	assert_eq!(
		collected(manifold.version_full(&version)).await,
		[Some((cell(MEMBER, "a"), 1)), Some((cell(MEMBER, "b"), 2)), None],
		"a group row whose value does not decode is an error item in its cell's place in the \
		 full state, and the anchor's value does not follow it",
	);

	assert_eq!(
		collected(manifold.version_type(&version, &member)).await,
		[Some(("a".into(), 1)), Some(("b".into(), 2)), None],
		"and likewise in its type's cells",
	);

	assert_eq!(
		damage_checked(manifold.version_get(&version, &member, "c").await),
		None,
		"and a point read of it is an error",
	);

	Ok(())
}

#[tokio::test]
async fn a_group_row_with_a_damaged_key_names_no_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!k:x");
	let without_position: GroupRunPrefix<'_> = (room_id, 902, MEMBER, "c", Interfix);

	store(manifold, &damaged_group(room_id))?;
	manifold
		.db
		.roomgroupcellposition_shorteventid
		.insert(&serialize_key(without_position)?, encode_cell(Some(9)));

	let version = version_of(manifold, 902).await?;
	let member = StateEventType::from(MEMBER);
	let full = collected(manifold.version_full(&version)).await;
	let of_type = collected(manifold.version_type(&version, &member)).await;
	let (full_errors, full_cells): (Vec<_>, Vec<_>) = full.into_iter().partition(Option::is_none);

	let (type_errors, type_cells): (Vec<_>, Vec<_>) =
		of_type.into_iter().partition(Option::is_none);

	assert_eq!(
		(full_errors.len(), type_errors.len()),
		(1, 1),
		"a group row whose key does not decode is one error item in each read",
	);

	assert_eq!(
		full_cells,
		[("a", 1), ("b", 2), ("c", 3)].map(|(key, event)| Some((cell(MEMBER, key), event))),
		"and it hides no cell of the full state",
	);

	assert_eq!(
		type_cells,
		[("a", 1), ("b", 2), ("c", 3)].map(|(key, event)| Some((key.into(), event))),
		"nor one of its type's",
	);

	Ok(())
}

/// Builds two chain versions and five side versions over them.
///
/// 604 starts a group over 600 that 606 and then 610 continue, and 608 copies
/// 604 into a group of its own; 612 starts a group over 602.
fn overlays(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(600, &[
		set(MEMBER, "a", 1),
		set(MEMBER, "b", 2),
		set(MEMBER, "c", 3),
		set(MEMBER_X, "a", 4),
	]);

	oracle.chain(602, &[set(MEMBER, "a", 5)]);
	oracle.side(604, 600, &[
		set(MEMBER, "b", 10),
		unset(MEMBER, "c"),
		set(MEMBER, "d", 11),
		set(MEMBER, "", 12),
		set(MEMBER, "aa", 16),
	]);

	oracle.side(606, 604, &[set(MEMBER, "b", 13), set(MEMBER, "e", 14)]);
	oracle.side(608, 604, &[set(MEMBER, "f", 15)]);
	oracle.side(610, 606, &[unset(MEMBER, "d")]);
	oracle.side(612, 602, &[unset(MEMBER, "a")]);
	oracle
}

/// Builds the versions a damaged group row is read at.
///
/// The anchor holds the damaged cell, so a read that took the damage for an
/// absence and fell back to the anchor would answer the anchor's value.
fn damaged_group(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(900, &[set(MEMBER, "a", 1), set(MEMBER, "c", 3)]);
	oracle.side(902, 900, &[set(MEMBER, "b", 2)]);
	oracle
}
