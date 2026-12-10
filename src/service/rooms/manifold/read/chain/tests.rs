use std::iter::once;

use futures::{Stream, StreamExt, TryStreamExt};
use ruma::{RoomId, events::StateEventType, room_id};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use crate::{
	rooms::manifold::{
		Service,
		key::{MainKey, Position, TypePrefix},
		meta::Kind,
		tests::{
			oracle::{Edit, Oracle, STATE_KEYS, TYPES, set, unset},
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

#[tokio::test]
async fn full_state_at_every_position() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let room_id = room_id!("!e:x");
	let runs = (300..400)
		.step_by(2)
		.enumerate()
		.map(|(version, position)| (position, run_edits(version, position)))
		.chain(once((400, vec![unset(MEMBER, "a")])))
		.fold(Oracle::new(room_id), chained);

	let interleaved = (301..400)
		.step_by(2)
		.map(|position| (position, interleaved_edits(position)))
		.fold(Oracle::new(room_id!("!e:x.y")), chained);

	store(manifold, &runs)?;
	store(manifold, &interleaved)?;
	put_main(manifold, &RawRow {
		room_id,
		kind: MEMBER,
		state_key: "z",
		position: 402,
		value: &[0x5A],
	})?;

	put_undecodable(manifold, room_id, MEMBER, 402)?;

	let damage = [
		(402, stored(&[MEMBER.as_bytes(), b"z"])),
		(402, stored(&[MEMBER.as_bytes(), &[LEAD]])),
	];

	let cases = [(&runs, &damage[..]), (&interleaved, &[][..])]
		.into_iter()
		.cartesian_product(299..=403);

	for ((oracle, damage), position) in cases {
		let room_id = oracle.room_id();
		let read = collected(full_scan(manifold, room_id, position)).await;
		let expected = expected_full(oracle, position, damage);

		assert_eq!(read, expected, "{room_id}'s full state at {position}");
	}

	Ok(())
}

#[tokio::test]
async fn chain_reads_match_random_histories() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let manifold = &fixture.services.manifold;
	let histories = [
		Oracle::random(room_id!("!g:x"), 1001, 1, 200),
		Oracle::random(room_id!("!h:x"), 1002, 2, 200),
	];

	histories
		.iter()
		.try_for_each(|oracle| store(manifold, oracle))?;

	let chain_versions = histories.iter().flat_map(|oracle| {
		oracle
			.handles()
			.filter(move |&handle| oracle.kind(handle) == Kind::Chain)
			.map(move |handle| (oracle, handle))
	});

	for (oracle, handle) in chain_versions {
		reads_match(manifold, oracle, handle).await?;
	}

	Ok(())
}

async fn reads_match(manifold: &Service, oracle: &Oracle, handle: u64) -> Result {
	let room_id = oracle.room_id();
	let full: Vec<_> = manifold
		.chain_full(room_id, handle)
		.try_collect()
		.await?;

	assert_eq!(full, oracle.full(handle), "{room_id}'s full state at {handle}");

	for kind in TYPES {
		let event_type = StateEventType::from(kind);
		let of_type: Vec<_> = manifold
			.chain_type(room_id, &event_type, handle)
			.try_collect()
			.await?;

		assert_eq!(of_type, oracle.of_type(handle, kind), "{room_id}'s {kind} cells at {handle}");
	}

	for (kind, state_key) in TYPES.into_iter().cartesian_product(STATE_KEYS) {
		let event_type = StateEventType::from(kind);
		let read = manifold
			.chain_get(room_id, &event_type, state_key, handle)
			.await?;

		let expected = oracle.get(handle, kind, state_key);

		assert_eq!(read, expected, "{room_id} reads {kind} {state_key:?} at {handle}");
	}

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

/// Returns the edits of the `version`th of fifty versions.
///
/// One cell is set in every version, one in the first seventeen, one in the
/// first sixteen and three in the first only, so a full scan meets runs of one
/// row, of the reseek bound, of one more than it, and of fifty.
fn run_edits(version: usize, position: u64) -> Vec<Edit> {
	let first = version == 0;
	let in_seventeen = version < 17;
	let in_sixteen = version < 16;

	[
		Some(set(MEMBER, "d", event_at(position, 0))),
		in_seventeen.then(|| set(MEMBER, "c", event_at(position, 1))),
		in_sixteen.then(|| set(MEMBER, "b", event_at(position, 2))),
		first.then(|| set(MEMBER, "a", event_at(position, 3))),
		first.then(|| set(MEMBER_X, "a", event_at(position, 4))),
		first.then(|| set(MEMBER, "", event_at(position, 5))),
	]
	.into_iter()
	.flatten()
	.collect()
}

fn interleaved_edits(position: u64) -> Vec<Edit> {
	vec![
		set(MEMBER, "a", event_at(position, 0)),
		set(MEMBER, "b", event_at(position, 1)),
		set(MEMBER_X, "a", event_at(position, 2)),
	]
}

/// Returns an event distinct for every position and cell below ten.
fn event_at(position: u64, cell: u64) -> ShortEventId {
	position.saturating_mul(10).saturating_add(cell)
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

/// Returns a full-state scan that outlives the room id created here.
fn full_scan<'a>(
	manifold: &'a Service,
	room_id: &RoomId,
	position: u64,
) -> impl Stream<Item = Result<(TypeStateKey, ShortEventId)>> + Send + 'a {
	let room_id = room_id.to_owned();

	manifold.chain_full(&room_id, position)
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

/// Returns a full-state scan's expected items at a position.
///
/// The oracle's cells, and as `None` each damaged row at or before the
/// position, in stored order.
fn expected_full(
	oracle: &Oracle,
	position: u64,
	damage: &[Damage],
) -> Vec<Option<(TypeStateKey, ShortEventId)>> {
	let present = oracle
		.chain_at(position)
		.map(|handle| oracle.full(handle))
		.unwrap_or_default()
		.into_iter()
		.map(|((event_type, state_key), event)| {
			let names = stored(&[event_type.to_cow_str().as_bytes(), state_key.as_bytes()]);

			(names, ((event_type, state_key), event))
		});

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
