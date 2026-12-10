use std::{iter::once, sync::Arc};

use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::KeyBuf;
use tuwunel_matrix::ShortEventId;

use super::{EVENT_ROWS, Staging, T, assert_staged, full, prev, prev_row};
use crate::{
	Services,
	rooms::{
		manifold::{
			At, Before, Derived,
			tests::{
				delta_of,
				oracle::{Edit, Oracle, cell, set},
				rows::store,
				writer::{chain_of, executed, expected_rows, get, position, side_of},
			},
			write::side::GroupKind,
		},
		short::ShortStateHash,
		state::event_row::State as EventState,
	},
	test_utils::{expected_at_write, fixture},
};

/// Says where a test expects a staged before-state to land, and which prev's
/// row its write records it on.
///
/// A version that continues a group also moves that group's tail row; one that
/// opens its own group writes none.
struct Recording<'a> {
	room_id: &'a RoomId,

	/// `None` means the version opens its own group.
	group: Option<u64>,

	anchor: u64,

	rows: &'a [Edit],

	/// The prev and its before-state.
	prev: (ShortEventId, ShortStateHash),

	case: &'a str,
}

/// A staged before-state's version and the prev's record of it land in the
/// event's one write, the record 17 bytes naming the version.
///
/// The version holds the prev's cell over the prev's before-state with every
/// other cell read through, so the two differ in that cell alone; over a side
/// base the same write also moves the group's tail.
#[tokio::test]
async fn records_the_state_on_its_prev_in_the_same_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!s:x");
	let anchor = position(services);
	let group = position(services);
	let anchored = [set(T, "a", 1), set(T, "b", 2), set(T, "c", 3)];
	let oracle = chain_of(Oracle::new(room_id), anchor, &anchored);
	let oracle = side_of(oracle, group, anchor, &[set(T, "d", 4)]);

	store(manifold, &oracle)?;
	prev_row(services, 60, anchor, None);
	prev_row(services, 61, group, None);

	let state_lock = services.state.mutex.lock(room_id).await;
	let read = prev(60, "a", anchor, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	let rows = [set(T, "a", 60)];
	let case = "the prev's record over a chain base";
	let expected = Recording {
		room_id,
		group: None,
		anchor,
		rows: &rows,
		prev: (60, anchor),
		case,
	};

	let minted = landed(services, before, expected).await?;
	let cells = [(cell(T, "a"), 60), (cell(T, "b"), 2), (cell(T, "c"), 3)];
	let held: Vec<_> = full(manifold, minted).await?;

	assert_eq!(held, cells, "{case}: {minted} reads every other cell from its base");
	assert_eq!(
		get(manifold, minted, T, "a").await?,
		Some(60),
		"{case}: {minted} reads the prev's cell"
	);
	assert_eq!(delta_of(manifold, anchor, minted).await?, rows, "{case}: the prev's cell alone");

	let read = prev(61, "e", group, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	let rows = [set(T, "e", 61)];
	let case = "the prev's record over a side base, its group continued";
	let expected = Recording {
		room_id,
		group: Some(group),
		anchor,
		rows: &rows,
		prev: (61, group),
		case,
	};

	let continued = landed(services, before, expected).await?;

	drop(state_lock);

	assert_eq!(
		delta_of(manifold, group, continued).await?,
		rows,
		"{case}: the prev's cell alone"
	);

	Ok(())
}

/// A committed before-state stages nothing, and a rewritten prev's version is
/// staged without its record.
///
/// The prev's row keeps the bare 8 bytes it had.
#[tokio::test]
async fn committed_or_unrecorded_state_preserves_the_prev_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!n:x");
	let anchor = position(services);
	let second = position(services);
	let oracle = chain_of(Oracle::new(room_id), anchor, &[set(T, "a", 1)]);
	let oracle = chain_of(oracle, second, &[set(T, "a", 2)]);

	store(manifold, &oracle)?;
	prev_row(services, 62, second, None);

	let (txn, handle, count) =
		manifold.stage_before_state(services.db.txn(), Before::Committed(anchor));

	assert!(txn.is_empty(), "a committed before-state stages nothing");
	assert_eq!(handle, anchor, "a committed before-state keeps its handle");
	assert!(count.is_none(), "a committed before-state draws no count");

	let state_lock = services.state.mutex.lock(room_id).await;
	let read = prev(62, "a", anchor, None);
	let derived = Derived::Prev(&read);
	let before = manifold
		.before_state(room_id, &derived, None, None, &state_lock)
		.await;

	let rows = [set(T, "a", 62)];
	let expected = Staging {
		kind: GroupKind::New,
		anchor,
		changes: &rows,
		prev_to_record: None,
		replaced: None,
		case: "a rewritten prev's version",
	};

	assert_staged(&before, expected);

	let (txn, minted, count) = manifold.stage_before_state(services.db.txn(), before?);

	assert_eq!(count.as_deref(), Some(&minted), "the version's handle is the count drawn");

	let at = At::Side { group: minted, position: minted, anchor };
	let expected = expected_rows(room_id, at, &rows);
	let seen = expected_at_write(services, &expected, executed(txn)).await?;

	drop(count);
	drop(state_lock);

	assert_eq!(seen, vec![Some(true); expected.len()], "{minted} lands in one write");

	let row = services.db[EVENT_ROWS]
		.get(&62_u64.to_be_bytes())
		.await?;

	assert_eq!(*row, second.to_be_bytes(), "the rewritten prev's row keeps its 8 bytes");

	Ok(())
}

/// Stages a before-state in a write of its own and returns its handle.
///
/// The version and the prev's record of it must land together, the record
/// naming the prev's before-state and the version.
async fn landed(
	services: &Arc<Services>,
	before: Result<Before>,
	Recording { room_id, group, anchor, rows, prev, case }: Recording<'_>,
) -> Result<u64> {
	let (event, base) = prev;
	let expected = Staging {
		kind: group.map_or(GroupKind::New, GroupKind::Continue),
		anchor,
		changes: rows,
		prev_to_record: Some(prev),
		replaced: None,
		case,
	};

	assert_staged(&before, expected);

	let (txn, position, count) = services
		.manifold
		.stage_before_state(services.db.txn(), before?);

	assert_eq!(count.as_deref(), Some(&position), "{case}: the handle is the count drawn");

	let at = At::Side {
		group: group.unwrap_or(position),
		position,
		anchor,
	};

	let record = EventState { before: base, after: Some(position) }.encode();
	let row = (EVENT_ROWS, KeyBuf::from_slice(&event.to_be_bytes()), Some(record.to_vec()));
	let expected: Vec<_> = expected_rows(room_id, at, rows)
		.into_iter()
		.chain(once(row))
		.collect();

	let seen = expected_at_write(services, &expected, executed(txn)).await?;

	drop(count);

	assert_eq!(seen, vec![Some(true); expected.len()], "{case}: {position} lands in one write");

	Ok(position)
}
