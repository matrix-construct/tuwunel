use std::sync::Arc;

use futures::TryStreamExt;
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{
	Error, Result,
	config::Figment,
	itertools::Itertools,
	utils::{stream::TryReadyExt, u64_from_bytes},
};
use tuwunel_database::{Interfix, KeyVal, SEP};
use tuwunel_matrix::ShortEventId;

use super::{GroupKind, Grouped};
use crate::{
	Services,
	rooms::{
		manifold::{
			At, Service, Version,
			key::key_buf,
			meta::{TailKey, decode_tail, encode_tail},
			tests::{
				oracle::{Edit, Oracle, set, unset},
				rows::store,
				writer::{
					assert_versions, chain_of, executed, expected_rows, is_inconsistent, point,
					position, side_of,
				},
			},
		},
		state::RoomMutexGuard,
	},
	test_utils::{expected_at_write, failed_read, fixture},
};

const META: &str = "shortstatehash_statemeta";
const T: &str = "t";

/// Says where a test expects a staged side version to land, and which rows
/// its write holds.
struct Landing<'a> {
	room_id: &'a RoomId,

	/// `None` means the version opens its own group.
	group: Option<u64>,

	anchor: u64,

	rows: &'a [Edit],

	case: &'a str,
}

/// A one-version group holds the cells its state changes over its anchor,
/// under its own position, and writes no tail row.
///
/// The anchor is not the room's tail, so the group reads its unchanged cells
/// from the anchor; a state equal to the anchor's mints nothing.
#[tokio::test]
async fn one_version_groups_hold_their_difference() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!g:x");
	let anchor = position(services);
	let tail = position(services);
	let anchored = [set(T, "a", 1), set(T, "b", 2), set(T, "c", 3)];
	let oracle = chain_of(Oracle::new(room_id), anchor, &anchored);
	let oracle = chain_of(oracle, tail, &[set(T, "a", 4)]);

	store(manifold, &oracle)?;
	point(services, room_id, tail).await;

	let edits = [set(T, "b", 5), unset(T, "c"), set(T, "d", 6)];
	let state = [set(T, "a", 1), set(T, "b", 5), set(T, "d", 6)];
	let first = grouped(manifold, room_id, anchor, &state).await?;

	assert_eq!(first.changes(), edits, "the group differs from its anchor, not from the tail");

	let case = "a group whose id is its own position";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &edits,
		case,
	};

	let r1 = landed(services, first, expected).await?;

	assert!(stored_tails(services).await?.is_empty(), "a one-version group has no tail row");

	let oracle = side_of(oracle, r1, anchor, &edits);
	let state = [set(T, "a", 7), set(T, "b", 2), set(T, "c", 3)];
	let second = grouped(manifold, room_id, anchor, &state).await?;
	let rows = [set(T, "a", 7)];
	let case = "a second group over the same anchor";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r2 = landed(services, second, expected).await?;
	let oracle = side_of(oracle, r2, anchor, &rows);
	let alias = prepared(manifold, room_id, anchor, &anchored).await?;

	assert!(alias.is_none(), "the anchor's own state is its alias: {alias:?}");
	assert_eq!(get(manifold, r1, T, "a").await?, Some(1), "{r1} reads its anchor's cell");

	assert_versions(manifold, &oracle).await
}

/// A side group needs a chain version of its own room as its anchor.
///
/// A side version, a handle with no meta row and another room's chain version
/// each refuse the group as an inconsistency in the room's state.
#[tokio::test]
async fn groups_refuse_an_anchor_that_is_not_a_chain_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!n:x");
	let chained = position(services);
	let sided = position(services);
	let missing = position(services);
	let foreign = position(services);
	let oracle = chain_of(Oracle::new(room_id), chained, &[set(T, "a", 1)]);
	let oracle = side_of(oracle, sided, chained, &[set(T, "b", 2)]);
	let other = chain_of(Oracle::new(room_id!("!n:y")), foreign, &[set(T, "a", 1)]);

	store(manifold, &oracle)?;
	store(manifold, &other)?;

	let state = [set(T, "a", 3)];
	let cases = [
		(sided, "a side version"),
		(missing, "a handle with no meta row"),
		(foreign, "another room's chain version"),
	];

	for (anchor, case) in cases {
		let refusal = prepared(manifold, room_id, anchor, &state).await;

		assert!(refusal.as_ref().is_err_and(is_inconsistent), "{case} refuses: {refusal:?}");
	}

	let accepted = prepared(manifold, room_id, chained, &state).await?;

	assert!(accepted.is_some(), "the room's chain version anchors the group");

	Ok(())
}

/// A branch over a side version continues its group from the group's tail, and
/// otherwise copies the rows its base reads onto the same anchor.
///
/// A copy restates the group's rows at or before its base, empty rows
/// included, and none after it; a group without a tail row continues from its
/// id, and a branch over a chain version opens a one-version group.
#[tokio::test]
async fn branches_continue_their_group_or_copy_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!b:x");
	let anchor = position(services);
	let oracle = chain_of(Oracle::new(room_id), anchor, &[set(T, "a", 1), set(T, "b", 2)]);

	store(manifold, &oracle)?;

	let state_lock = services.state.mutex.lock(room_id).await;
	let first = grouped(manifold, room_id, anchor, &[set(T, "a", 1), set(T, "b", 10)]).await?;
	let rows = [set(T, "b", 10)];
	let case = "r1 opens a group";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r1 = landed(services, first, expected).await?;
	let oracle = side_of(oracle, r1, anchor, &rows);

	let rows = [set(T, "b", 12)];
	let case = "r2 continues r1's group, which has no tail row";
	let expected = Landing {
		room_id,
		group: Some(r1),
		anchor,
		rows: &rows,
		case,
	};

	let r2 = branch(services, &state_lock, r1, set(T, "b", 12), expected).await?;
	let oracle = side_of(oracle, r2, r1, &rows);

	let rows = [set(T, "b", 10), set(T, "d", 13)];
	let case = "r3 copies r1's group as r1 reads it, (t,b)=10 and not 12, onto the chain";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r3 = branch(services, &state_lock, r1, set(T, "d", 13), expected).await?;
	let oracle = side_of(oracle, r3, r1, &[set(T, "d", 13)]);

	let rows = [unset(T, "a")];
	let case = "r4 continues r1's group from its tail r2";
	let expected = Landing {
		room_id,
		group: Some(r1),
		anchor,
		rows: &rows,
		case,
	};

	let r4 = branch(services, &state_lock, r2, unset(T, "a"), expected).await?;
	let oracle = side_of(oracle, r4, r2, &rows);

	let rows = [set(T, "e", 14)];
	let case = "r5 continues r3's group, which has no tail row";
	let expected = Landing {
		room_id,
		group: Some(r3),
		anchor,
		rows: &rows,
		case,
	};

	let r5 = branch(services, &state_lock, r3, set(T, "e", 14), expected).await?;
	let oracle = side_of(oracle, r5, r3, &rows);

	let rows = [set(T, "f", 15)];
	let case = "r6 continues r1's group from its tail r4";
	let expected = Landing {
		room_id,
		group: Some(r1),
		anchor,
		rows: &rows,
		case,
	};

	let r6 = branch(services, &state_lock, r4, set(T, "f", 15), expected).await?;
	let oracle = side_of(oracle, r6, r4, &rows);

	let rows = [unset(T, "a"), set(T, "b", 12), set(T, "g", 16)];
	let case = "r7 copies r1's group at r4, its empty (t,a) row included";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r7 = branch(services, &state_lock, r4, set(T, "g", 16), expected).await?;
	let oracle = side_of(oracle, r7, r4, &[set(T, "g", 16)]);

	let rows = [set(T, "h", 17)];
	let case = "r8 opens a one-version group on the chain";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r8 = branch(services, &state_lock, anchor, set(T, "h", 17), expected).await?;
	let oracle = side_of(oracle, r8, anchor, &rows);

	let rows = [unset(T, "a"), set(T, "b", 18)];
	let case = "r9 copies r1's group at r4, its (t,b) row replaced";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r9 = branch(services, &state_lock, r4, set(T, "b", 18), expected).await?;
	let oracle = side_of(oracle, r9, r4, &[set(T, "b", 18)]);

	let rows = [set(T, "aa", 19), unset(T, "a"), set(T, "b", 12)];
	let case = "r10 copies r1's group at r4, (t,aa) inserted ahead of (t,a) in stored order";
	let expected = Landing {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		case,
	};

	let r10 = branch(services, &state_lock, r4, set(T, "aa", 19), expected).await?;
	let oracle = side_of(oracle, r10, r4, &[set(T, "aa", 19)]);

	drop(state_lock);

	assert_eq!(get(manifold, r7, T, "a").await?, None, "{r7} reads (t,a) absent");
	assert_eq!(
		stored_tails(services).await?,
		oracle.tails().collect_vec(),
		"each continued group's tail row names its newest version",
	);

	assert_versions(manifold, &oracle).await
}

/// A tail row that does not decode, or whose read fails, refuses the branch.
///
/// Neither reads as a group with no tail row, which would continue the group
/// from its id past the version already after it.
#[tokio::test]
async fn a_tail_that_cannot_be_read_refuses_the_branch() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!u:x");
	let anchor = position(services);
	let group = position(services);
	let tail = position(services);
	let oracle = chain_of(Oracle::new(room_id), anchor, &[set(T, "a", 1)]);
	let oracle = side_of(oracle, group, anchor, &[set(T, "b", 2)]);
	let oracle = side_of(oracle, tail, group, &[set(T, "b", 3)]);

	store(manifold, &oracle)?;

	let state_lock = services.state.mutex.lock(room_id).await;
	let base = resolved(manifold, group).await?;
	let key = key_buf::<TailKey>((group, Interfix));

	services.db[META].insert(&key, [0_u8; 7]);

	let short = manifold
		.prepare_branch(&base, set(T, "c", 4), &state_lock)
		.await;

	assert!(
		matches!(short, Err(Error::TryFromSlice(_))),
		"a 7-byte tail row refuses the branch: {short:?}"
	);

	services.db[META].insert(&key, encode_tail(tail));

	let restored = manifold
		.prepare_branch(&base, set(T, "c", 4), &state_lock)
		.await?;

	assert_eq!(restored.kind, GroupKind::New, "a readable tail past the base copies the group");

	manifold.tail_read.fail();

	let failed = manifold
		.prepare_branch(&base, set(T, "c", 4), &state_lock)
		.await;

	let expected = failed_read().to_string();

	assert!(
		failed
			.as_ref()
			.is_err_and(|error| error.to_string() == expected),
		"a failed tail read refuses the branch: {failed:?}"
	);

	Ok(())
}

async fn branch(
	services: &Arc<Services>,
	state_lock: &RoomMutexGuard,
	base: u64,
	change: Edit,
	landing: Landing<'_>,
) -> Result<u64> {
	let manifold = &services.manifold;
	let version = resolved(manifold, base).await?;
	let grouped = manifold
		.prepare_branch(&version, change, state_lock)
		.await?;

	landed(services, grouped, landing).await
}

/// Stages a prepared side version in a write of its own and returns its handle.
///
/// The version must hold the rows the test expects, and its write must land
/// them together, the version's meta row and a continuation's tail row
/// included.
async fn landed(
	services: &Arc<Services>,
	grouped: Grouped,
	Landing { room_id, group, anchor, rows, case }: Landing<'_>,
) -> Result<u64> {
	assert_eq!(grouped.changes(), rows, "{case}: the prepared rows");

	let (txn, position, count) = services
		.manifold
		.stage_group(services.db.txn(), grouped);

	assert_eq!(*count, position, "{case}: the handle is the count drawn");

	let at = At::Side {
		group: group.unwrap_or(position),
		position,
		anchor,
	};

	let expected = expected_rows(room_id, at, rows);
	let seen = expected_at_write(services, &expected, executed(txn)).await?;

	drop(count);

	assert_eq!(seen, vec![Some(true); expected.len()], "{case}: {position} lands in one write");

	Ok(position)
}

async fn grouped(
	manifold: &Service,
	room_id: &RoomId,
	anchor: u64,
	state: &[Edit],
) -> Result<Grouped> {
	let grouped = prepared(manifold, room_id, anchor, state).await?;

	Ok(grouped.expect("a state unlike its anchor's prepares a group"))
}

/// Prepares a group from a full state given as edits; an edit with no event is
/// left out of the state.
async fn prepared(
	manifold: &Service,
	room_id: &RoomId,
	anchor: u64,
	state: &[Edit],
) -> Result<Option<Grouped>> {
	let cells = state
		.iter()
		.filter_map(|(cell, event)| event.map(|event| (cell, event)));

	manifold
		.prepare_group(room_id, anchor, cells)
		.await
}

async fn get(
	manifold: &Service,
	handle: u64,
	kind: &str,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let version = resolved(manifold, handle).await?;

	manifold
		.version_get(&version, &StateEventType::from(kind), state_key)
		.await
}

async fn resolved(manifold: &Service, handle: u64) -> Result<Version> {
	let version = manifold.resolve(handle).await?;

	Ok(version.expect("the handle has a meta row"))
}

async fn stored_tails(services: &Services) -> Result<Vec<(u64, u64)>> {
	services.db[META]
		.raw_stream()
		.ready_try_filter_map(tail_entry)
		.try_collect()
		.await
}

/// Decodes a meta map row when it is a tail row.
///
/// A tail row's key is its group and the interfix, one byte longer than the
/// handle that keys a meta row.
fn tail_entry((key, value): KeyVal<'_>) -> Result<Option<(u64, u64)>> {
	let Some((&interfix, group)) = key
		.split_last()
		.filter(|_| key.len() > size_of::<u64>())
	else {
		return Ok(None);
	};

	assert_eq!(interfix, SEP, "a tail key ends with the interfix");

	Ok(Some((u64_from_bytes(group)?, decode_tail(value)?)))
}
