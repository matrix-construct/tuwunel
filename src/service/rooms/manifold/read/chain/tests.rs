use std::iter::once;

use futures::{Stream, StreamExt};
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::{ShortEventId, StateKey};

use crate::{
	rooms::manifold::{
		Service,
		key::{MainKey, Position, TypePrefix},
		tests::{
			oracle::{Edit, Oracle, TYPES, set, unset},
			rows::store,
		},
	},
	test_utils::fixture,
};

const MEMBER: &str = TYPES[0];
const MEMBER_X: &str = TYPES[1];

// The separator as stored, pinned apart from the codec's constant so a change
// there fails these tests.
const SEP: u8 = 0xFF;

// A lone UTF-8 lead byte: a state key holding it does not decode.
const LEAD: u8 = 0xC3;

const POINT_CELLS: [(&str, &str); 5] =
	[(MEMBER_X, "a"), (MEMBER, "aa"), (MEMBER, "a"), (MEMBER, "b"), (MEMBER, "")];

// A damaged row: its position and its cell's names as `stored` writes them.
type Damage = (u64, Vec<u8>);

/// A main-map row a test writes by hand, with any value bytes.
struct RawRow<'a> {
	room_id: &'a RoomId,
	kind: &'a str,
	state_key: &'a str,
	position: u64,
	value: &'a [u8],
}

#[tokio::test]
async fn point_reads_answer_at_between_and_before_versions() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!a:x");
	let rooms = [
		point_versions(room_id, &[100, 102, 104, 106], 0),
		point_versions(room_id!("!a:x.y"), &[101, 103, 105], 10),
	];

	rooms
		.iter()
		.try_for_each(|oracle| store(manifold, oracle))?;

	put_main(manifold, &RawRow {
		room_id,
		kind: MEMBER,
		state_key: "d",
		position: 108,
		value: &[0x5A; 7],
	})?;

	let older = RawRow {
		room_id,
		kind: MEMBER,
		state_key: "e",
		position: 104,
		value: &9_u64.to_be_bytes(),
	};

	put_main(manifold, &older)?;
	put_longer(manifold, &RawRow { position: 108, ..older })?;

	let cases = rooms
		.iter()
		.cartesian_product(POINT_CELLS)
		.cartesian_product(99..=109);

	for ((oracle, (kind, state_key)), position) in cases {
		let room_id = oracle.room_id();
		let event_type = StateEventType::from(kind);
		let read = manifold
			.chain_get(room_id, &event_type, state_key, position)
			.await?;

		let expected = oracle
			.chain_at(position)
			.and_then(|handle| oracle.get(handle, kind, state_key));

		assert_eq!(read, expected, "{room_id} reads {kind} {state_key:?} at {position}");
	}

	let event_type = StateEventType::from(MEMBER);
	let damaged = manifold
		.chain_get(room_id, &event_type, "d", 108)
		.await;

	assert!(
		damaged.is_err_and(|error| !error.is_not_found()),
		"a value of the wrong width is an error, never an absence",
	);

	let before = manifold
		.chain_get(room_id, &event_type, "d", 107)
		.await?;

	assert_eq!(before, None, "a position before the damaged row reads no row");

	for position in [108, 109] {
		let longer = manifold
			.chain_get(room_id, &event_type, "e", position)
			.await;

		assert!(
			longer.is_err_and(|error| !error.is_not_found()),
			"a longer row in a cell's run is an error at {position}, never an absence",
		);
	}

	let older = manifold
		.chain_get(room_id, &event_type, "e", 107)
		.await?;

	assert_eq!(older, Some(9), "a position before the longer row reads the older one");

	Ok(())
}

#[tokio::test]
async fn type_scans_read_one_type_at_a_position() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!c:x");
	let neighbour_id = room_id!("!c:x.y");
	let initial = vec![
		set(MEMBER, "", 1),
		set(MEMBER, "a", 2),
		set(MEMBER, "aa", 3),
		set(MEMBER_X, "a", 4),
	];

	let oracle = [
		(200, initial),
		(202, vec![unset(MEMBER, "a"), set(MEMBER, "b", 5)]),
		(204, vec![set(MEMBER, "a", 6)]),
	]
	.into_iter()
	.fold(Oracle::new(room_id), chained);

	let neighbour = chained(Oracle::new(neighbour_id), (201, vec![set(MEMBER, "a", 7)]));

	store(manifold, &oracle)?;
	store(manifold, &neighbour)?;
	put_main(manifold, &RawRow {
		room_id,
		kind: MEMBER,
		state_key: "d",
		position: 206,
		value: &[0x5A; 9],
	})?;

	put_undecodable(manifold, room_id, MEMBER, 206)?;

	let damage = [(206, stored(&[b"d"])), (206, stored(&[&[LEAD]]))];

	for position in 199..=207 {
		let read = collected(type_scan(manifold, room_id, MEMBER, position)).await;
		let expected = expected_type(&oracle, MEMBER, position, &damage);

		assert_eq!(read, expected, "{room_id}'s {MEMBER} cells at {position}");
	}

	let read = collected(type_scan(manifold, room_id, MEMBER_X, 204)).await;

	assert_eq!(
		read,
		[Some((StateKey::from("a"), 4))],
		"a type's scan takes none of its extension's cells",
	);

	let read = collected(type_scan(manifold, neighbour_id, MEMBER, 205)).await;

	assert_eq!(
		read,
		[Some((StateKey::from("a"), 7))],
		"a room's scan takes none of another room's cells",
	);

	Ok(())
}

fn chained(mut oracle: Oracle, (position, edits): (u64, Vec<Edit>)) -> Oracle {
	oracle.chain(position, &edits);
	oracle
}

fn point_versions(room_id: &RoomId, positions: &[u64], offset: ShortEventId) -> Oracle {
	let event = |event: ShortEventId| event.saturating_add(offset);
	let versions = [
		vec![
			set(MEMBER, "a", event(1)),
			set(MEMBER, "", event(2)),
			set(MEMBER_X, "a", event(3)),
		],
		vec![unset(MEMBER, "a")],
		vec![set(MEMBER, "a", event(4))],
		vec![set(MEMBER, "b", event(5))],
	];

	positions
		.iter()
		.copied()
		.zip(versions)
		.fold(Oracle::new(room_id), chained)
}

/// Writes a main-map row a writer never would, with any value bytes.
fn put_main(manifold: &Service, row: &RawRow<'_>) -> Result {
	let key: MainKey<'_> = (row.room_id, row.kind, row.state_key, Position(row.position));

	manifold
		.db
		.roomcellposition_shorteventid
		.insert(&serialize_key(key)?, row.value);

	Ok(())
}

/// Writes a row whose key is a cell key with one byte more.
///
/// The extra byte keeps the run's bytes while making the key too long.
fn put_longer(manifold: &Service, row: &RawRow<'_>) -> Result {
	let key: MainKey<'_> = (row.room_id, row.kind, row.state_key, Position(row.position));
	let longer = [&*serialize_key(key)?, &[0x5A]].concat();

	manifold
		.db
		.roomcellposition_shorteventid
		.insert(&longer, row.value);

	Ok(())
}

/// Writes an absent cell whose state key is a lone UTF-8 lead byte.
///
/// No key decoder accepts it, so the row is damage whatever its value says.
fn put_undecodable(manifold: &Service, room_id: &RoomId, kind: &str, position: u64) -> Result {
	let prefix: TypePrefix<'_> = (room_id, kind, Interfix);
	let complemented = !position;
	let key = [&*serialize_key(prefix)?, &[LEAD, SEP], &complemented.to_be_bytes()].concat();

	manifold
		.db
		.roomcellposition_shorteventid
		.insert(&key, []);

	Ok(())
}

/// Returns a type scan that outlives the room id and type created here.
fn type_scan<'a>(
	manifold: &'a Service,
	room_id: &RoomId,
	kind: &str,
	position: u64,
) -> impl Stream<Item = Result<(StateKey, ShortEventId)>> + Send + 'a {
	let room_id = room_id.to_owned();
	let event_type = StateEventType::from(kind);

	manifold.chain_type(&room_id, &event_type, position)
}

/// Collects a stream's items, each error as `None`.
///
/// Each error is first shown not to read as an absence.
async fn collected<T>(items: impl Stream<Item = Result<T>>) -> Vec<Option<T>> {
	items.map(damage_checked).collect().await
}

fn damage_checked<T>(item: Result<T>) -> Option<T> {
	item.inspect_err(|error| {
		assert!(!error.is_not_found(), "damage reads as an error, never an absence: {error}");
	})
	.ok()
}

/// Returns a type scan's expected items at a position.
///
/// The oracle's cells, and as `None` each damaged row at or before the
/// position, in stored order.
fn expected_type(
	oracle: &Oracle,
	kind: &str,
	position: u64,
	damage: &[Damage],
) -> Vec<Option<(StateKey, ShortEventId)>> {
	let present = oracle
		.chain_at(position)
		.map(|handle| oracle.of_type(handle, kind))
		.unwrap_or_default()
		.into_iter()
		.map(|(state_key, event)| (stored(&[state_key.as_bytes()]), (state_key, event)));

	in_stored_order(present, damaged_by(damage, position))
}

fn damaged_by(damage: &[Damage], position: u64) -> impl Iterator<Item = Vec<u8>> + '_ {
	damage
		.iter()
		.filter(move |(at, _)| at.le(&position))
		.map(|(_, names)| names.clone())
}

fn in_stored_order<T>(
	present: impl Iterator<Item = (Vec<u8>, T)>,
	damaged: impl Iterator<Item = Vec<u8>>,
) -> Vec<Option<T>> {
	present
		.map(|(names, item)| (names, Some(item)))
		.chain(damaged.map(|names| (names, None)))
		.sorted_by(|(a, _), (b, _)| a.cmp(b))
		.map(|(_, item)| item)
		.collect()
}

/// Joins names as stored, each followed by the separator.
///
/// Plain byte order over the result is then stored order.
fn stored(names: &[&[u8]]) -> Vec<u8> {
	names
		.iter()
		.flat_map(|name| name.iter().copied().chain(once(SEP)))
		.collect()
}
