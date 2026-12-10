use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Error, Result, config::Figment};
use tuwunel_matrix::ShortEventId;

use super::{Chained, Parent, Prepared};
use crate::{
	rooms::manifold::{
		Service,
		tests::{
			oracle::{Oracle, TYPES, set, unset},
			rows::store,
			writer::point,
		},
	},
	test_utils::fixture,
};

const MEMBER: &str = TYPES[0];
const CREATE: &str = "m.room.create";

/// A prepare reads the event's cell at the room's tail, keeps the room's state
/// when the event is already there, and refuses a tail that names no chain
/// version of the room.
///
/// Prepares write nothing, so the cases share their rooms.
#[tokio::test]
async fn cell_prepares_read_the_replaced_cell() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let manifold = &services.manifold;
	let room_id = room_id!("!p:x");

	store(manifold, &versions(room_id))?;
	point(services, room_id, 102).await;

	let added = chained(prepared(manifold, room_id, MEMBER, "e", 5).await?);

	assert_eq!(added.room_id, room_id, "a version of the prepared room");
	assert_eq!(added.parent, Parent::Committed(102), "prepared against the tail");
	assert_eq!(added.changes(), [set(MEMBER, "e", 5)], "the event's cell changes");
	assert_eq!(added.replaced(), None, "a cell absent at the tail replaces nothing");

	let replacing = chained(prepared(manifold, room_id, MEMBER, "b", 6).await?);

	assert_eq!(replacing.replaced(), Some(2), "the tail's value of the cell is replaced");

	let restoring = chained(prepared(manifold, room_id, MEMBER, "a", 7).await?);

	assert_eq!(restoring.replaced(), None, "a cell removed at the tail, read at the tail");

	let kept = prepared(manifold, room_id, MEMBER, "c", 3).await?;

	assert!(matches!(kept, Prepared::Kept(102)), "an event already in place: {kept:?}");

	point(services, room_id, 104).await;

	let side = prepared(manifold, room_id, MEMBER, "a", 1).await;

	assert!(refused(&side), "a pointer naming a side version: {side:?}");

	let pointerless = room_id!("!p:x.y");
	let first = chained(prepared(manifold, pointerless, CREATE, "", 9).await?);

	assert_eq!(first.parent, Parent::Absent, "a room without state has no parent");
	assert_eq!(first.changes(), [set(CREATE, "", 9)], "the first version holds the event");
	assert_eq!(first.replaced(), None, "the first version replaces nothing");

	for (room_id, handle, message) in [
		(room_id!("!c:x"), 999, "a pointer whose handle has no meta row"),
		(room_id!("!e:x"), 100, "a pointer naming another room's version"),
	] {
		point(services, room_id, handle).await;

		let refusal = prepared(manifold, room_id, MEMBER, "a", 1).await;

		assert!(refused(&refusal), "{message}: {refusal:?}");
	}

	let damaged = room_id!("!f:x");

	services.db["roomid_shortstatehash"].insert(damaged.as_bytes(), [1, 2, 3]);

	let unreadable = prepared(manifold, damaged, MEMBER, "a", 1).await;

	assert!(
		unreadable
			.as_ref()
			.is_err_and(|error| !is_inconsistent(error)),
		"an unreadable pointer is its read's error: {unreadable:?}",
	);

	Ok(())
}

/// Builds room state whose tail, at 102, sits below a newer chain version and
/// a side version.
///
/// The cell `a` is set at 100, removed at the tail, and set again at 103.
fn versions(room_id: &RoomId) -> Oracle {
	let mut oracle = Oracle::new(room_id);

	oracle.chain(100, &[set(MEMBER, "a", 1), set(MEMBER, "b", 2)]);
	oracle.chain(102, &[unset(MEMBER, "a"), set(MEMBER, "c", 3)]);
	oracle.chain(103, &[set(MEMBER, "a", 8)]);
	oracle.side(104, 100, &[set(MEMBER, "d", 4)]);
	oracle
}

async fn prepared(
	manifold: &Service,
	room_id: &RoomId,
	kind: &str,
	state_key: &str,
	event: ShortEventId,
) -> Result<Prepared> {
	let kind = StateEventType::from(kind);

	manifold
		.prepare_cell(room_id, &kind, state_key, event)
		.await
}

fn chained(prepared: Prepared) -> Chained {
	let Prepared::New(chained) = prepared else {
		panic!("a new chain version is prepared: {prepared:?}");
	};

	*chained
}

fn refused(prepared: &Result<Prepared>) -> bool { prepared.as_ref().is_err_and(is_inconsistent) }

fn is_inconsistent(error: &Error) -> bool { matches!(error, Error::InconsistentRoomState(..)) }
