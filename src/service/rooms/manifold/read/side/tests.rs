use futures::{Stream, TryStreamExt};
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_database::serialize_key;
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use crate::{
	rooms::manifold::{
		Service, Version,
		key::{Position, SideKey},
		meta::Kind,
		tests::{
			collected, damage_checked,
			oracle::{Oracle, STATE_KEYS, TYPES, cell, set, unset},
			rows::store,
		},
	},
	test_utils::fixture,
};

// One item of a type or full-state read.
type CellRead<K> = Result<(K, ShortEventId)>;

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
		[
			Some((cell(MEMBER, "a"), 1)),
			Some((cell(MEMBER, "b"), 2)),
			None,
			Some((cell(MEMBER, "c"), 3)),
		],
		"a group row that does not decode is an error item in the full state, and the anchor's \
		 value for its cell still follows it",
	);

	assert_eq!(
		collected(manifold.version_type(&version, &member)).await,
		[Some(("a".into(), 1)), Some(("b".into(), 2)), None, Some(("c".into(), 3))],
		"and likewise in its type's cells",
	);

	assert_eq!(
		damage_checked(manifold.version_get(&version, &member, "c").await),
		None,
		"and a point read of it is an error",
	);

	Ok(())
}

/// Reads a version's full state, each type's cells and each of `cells`,
/// comparing every read with the oracle.
async fn reads_match<'c, Cells>(
	manifold: &Service,
	oracle: &Oracle,
	handle: u64,
	cells: Cells,
) -> Result
where
	Cells: IntoIterator<Item = (&'c str, &'c str)>,
{
	let room_id = oracle.room_id();
	let full: Vec<_> = full_at(manifold, handle)
		.await?
		.try_collect()
		.await?;

	assert_eq!(full, oracle.full(handle), "{room_id}'s full state at {handle}");

	for kind in TYPES {
		let of_type: Vec<_> = type_at(manifold, handle, kind)
			.await?
			.try_collect()
			.await?;

		assert_eq!(of_type, oracle.of_type(handle, kind), "{room_id}'s {kind} cells at {handle}");
	}

	let version = version_of(manifold, handle).await?;

	for (kind, state_key) in cells {
		let read = manifold
			.version_get(&version, &StateEventType::from(kind), state_key)
			.await?;

		let expected = oracle.get(handle, kind, state_key);

		assert_eq!(read, expected, "{room_id} reads {kind} {state_key:?} at {handle}");
	}

	Ok(())
}

/// Returns a full-state read that outlives the version resolved here.
async fn full_at(
	manifold: &Service,
	handle: u64,
) -> Result<impl Stream<Item = CellRead<TypeStateKey>> + Send + '_> {
	let version = version_of(manifold, handle).await?;

	Ok(manifold.version_full(&version))
}

/// Returns a type read that outlives the version and type created here.
async fn type_at<'a>(
	manifold: &'a Service,
	handle: u64,
	kind: &str,
) -> Result<impl Stream<Item = CellRead<StateKey>> + Send + 'a> {
	let version = version_of(manifold, handle).await?;
	let event_type = StateEventType::from(kind);

	Ok(manifold.version_type(&version, &event_type))
}

async fn version_of(manifold: &Service, handle: u64) -> Result<Version> {
	manifold
		.resolve(handle)
		.await
		.transpose()
		.expect("every stored handle has a meta row")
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
