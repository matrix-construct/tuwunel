use std::cmp::Ordering;

use ruma::{RoomId, room_id};
use serde::{Deserialize, Serialize};
use tuwunel_core::{Result, itertools::Itertools};
use tuwunel_database::{Interfix, SEP, deserialize_key, serialize_key};
use tuwunel_matrix::TypeStateKey;

use super::{
	GroupPrefix, GroupRunPrefix, GroupTypePrefix, IndexKey, MainKey, Position, RoomPrefix,
	RunPrefix, SideKey, TypePrefix, decode_cell, encode_cell, encoded_cmp, name_cmp,
};

const MEMBER: &str = "m.room.member";

/// Positions in increasing order.
///
/// Several hold `0xFF` bytes, which a decoder splitting at the separator would
/// cut short.
const POSITIONS: [u64; 5] =
	[1, 0x00FF_00FF_00FF_00FF, 0xFF00_FF00_FF00_FF00, 0xFFFF_FFFF_FFFF_FFFE, u64::MAX];

/// State keys at the edges of what UTF-8 allows.
///
/// The empty key, NUL, code points at the boundaries between encoded widths, and
/// the last code point; none encodes a `0xFF` byte.
const EDGE_STATE_KEYS: [&str; 7] =
	["", "\u{0}", "\u{7f}", "\u{80}", "\u{ffff}", "\u{10ffff}", "a\u{0}\u{10ffff}z"];

#[test]
fn position_stores_its_complement() -> Result {
	for position in POSITIONS {
		let stored = encoded(Position(position));

		assert_eq!(stored, u64::to_be_bytes(!position), "{position:#x} is stored complemented");
		assert_eq!(
			deserialize_key::<Position>(&stored)?,
			Position(position),
			"{position:#x} decodes back",
		);
	}

	for (earlier, later) in POSITIONS.into_iter().tuple_windows() {
		assert!(
			encoded(Position(later)) < encoded(Position(earlier)),
			"{later:#x} is stored before {earlier:#x}",
		);
	}

	Ok(())
}

#[test]
fn main_key_bytes() -> Result {
	let room = room_id!("!a:x");
	let position = Position(0xFF00_FF00_FF00_FF01);
	let key: MainKey<'_> = (room, MEMBER, "@a:x", position);
	let stored = encoded(key);
	let expected = concat(&[
		room.as_bytes(),
		&[SEP],
		MEMBER.as_bytes(),
		&[SEP],
		b"@a:x",
		&[SEP],
		&u64::to_be_bytes(!position.0),
	]);

	assert_eq!(stored, expected, "a main key is its fields in order, each separated");
	assert_eq!(deserialize_key::<MainKey<'_>>(&stored)?, key, "a main key decodes equal");

	Ok(())
}

#[test]
fn main_keys_round_trip_edge_state_keys() -> Result {
	let room = room_id!("!a:x");
	let positions = [0, 0x00FF_00FF_00FF_00FF, 0xFF00_FF00_FF00_FF00].map(Position);

	for (state_key, position) in EDGE_STATE_KEYS
		.into_iter()
		.cartesian_product(positions)
	{
		let key: MainKey<'_> = (room, MEMBER, state_key, position);

		assert_eq!(
			deserialize_key::<MainKey<'_>>(&encoded(key))?,
			key,
			"{state_key:?} at {position:?} round-trips",
		);
	}

	let position = Position(0x00FF_00FF_00FF_00FF);
	let empty = concat(&[
		room.as_bytes(),
		&[SEP],
		MEMBER.as_bytes(),
		&[SEP, SEP],
		&u64::to_be_bytes(!position.0),
	]);

	assert_eq!(
		encoded::<MainKey<'_>>((room, MEMBER, "", position)),
		empty,
		"an empty state key encodes as nothing",
	);

	Ok(())
}

#[test]
fn side_key_bytes() -> Result {
	let room = room_id!("!a:x");
	let group = 0xFF00_FF00_FF00_FF00_u64;
	let key: SideKey<'_> = (room, group, "m.room.name", "", Position(u64::MAX));
	let stored = encoded(key);
	let expected = concat(&[
		room.as_bytes(),
		&[SEP],
		&group.to_be_bytes(),
		&[SEP],
		b"m.room.name",
		&[SEP, SEP],
		&[0; 8],
	]);

	assert_eq!(stored, expected, "the group is stored plain, ahead of the type");
	assert_eq!(deserialize_key::<SideKey<'_>>(&stored)?, key, "a side key decodes equal");

	Ok(())
}

#[test]
fn index_key_bytes() -> Result {
	let room = room_id!("!a:x");
	let position = Position(0x0123_4567_89AB_CDEF);
	let key: IndexKey<'_> = (room, position);
	let stored = encoded(key);
	let expected = concat(&[room.as_bytes(), &[SEP], &u64::to_be_bytes(!position.0)]);

	assert_eq!(stored, expected, "an index key is the room and the complemented position");
	assert_eq!(deserialize_key::<IndexKey<'_>>(&stored)?, key, "an index key decodes equal");

	Ok(())
}

#[test]
fn prefixes_end_in_a_separator() {
	let room = room_id!("!a:x");
	let (group, position) = (9_u64, Position(7));
	let main = encoded::<MainKey<'_>>((room, MEMBER, "@a:x", position));
	let side = encoded::<SideKey<'_>>((room, group, MEMBER, "@a:x", position));
	let index = encoded::<IndexKey<'_>>((room, position));
	let room_prefix = encoded::<RoomPrefix<'_>>((room, Interfix));
	let type_prefix = encoded::<TypePrefix<'_>>((room, MEMBER, Interfix));
	let run_prefix = encoded::<RunPrefix<'_>>((room, MEMBER, "@a:x", Interfix));
	let group_prefix = encoded::<GroupPrefix<'_>>((room, group, Interfix));
	let group_type_prefix = encoded::<GroupTypePrefix<'_>>((room, group, MEMBER, Interfix));
	let group_run_prefix = encoded::<GroupRunPrefix<'_>>((room, group, MEMBER, "@a:x", Interfix));

	let fields = [
		(&room_prefix, concat(&[room.as_bytes(), &[SEP]])),
		(&type_prefix, concat(&[&room_prefix, MEMBER.as_bytes(), &[SEP]])),
		(&run_prefix, concat(&[&type_prefix, b"@a:x", &[SEP]])),
		(&group_prefix, concat(&[&room_prefix, &group.to_be_bytes(), &[SEP]])),
		(&group_type_prefix, concat(&[&group_prefix, MEMBER.as_bytes(), &[SEP]])),
		(&group_run_prefix, concat(&[&group_type_prefix, b"@a:x", &[SEP]])),
	];

	for (prefix, expected) in fields {
		assert_eq!(*prefix, expected, "a prefix is its fields, each followed by a separator");
	}

	let leads = [
		(&room_prefix, &main),
		(&room_prefix, &side),
		(&room_prefix, &index),
		(&type_prefix, &main),
		(&run_prefix, &main),
		(&group_prefix, &side),
		(&group_type_prefix, &side),
		(&group_run_prefix, &side),
	];

	for (prefix, key) in leads {
		assert!(key.starts_with(prefix), "{prefix:?} leads {key:?}");
	}

	let extended_type = encoded::<MainKey<'_>>((room, "m.room.member_x", "@a:x", position));
	let extended_room = encoded::<MainKey<'_>>((room_id!("!a:x.y"), MEMBER, "@a:x", position));

	assert!(!extended_type.starts_with(&type_prefix), "a type prefix stops at its type");
	assert!(!extended_room.starts_with(&room_prefix), "a room prefix stops at its room");
}

#[test]
fn skip_key_is_position_zero() {
	let room = room_id!("!a:x");
	let skip = encoded((room, MEMBER, "a", u64::MAX));

	assert_eq!(
		skip,
		encoded::<MainKey<'_>>((room, MEMBER, "a", Position(0))),
		"the run's skip key is its key at position zero",
	);

	for position in POSITIONS.map(Position) {
		assert!(
			encoded::<MainKey<'_>>((room, MEMBER, "a", position)) < skip,
			"the skip key sorts after {position:?}",
		);
	}

	assert!(
		skip < encoded::<MainKey<'_>>((room, MEMBER, "", Position(u64::MAX))),
		"the skip key sorts before the next run",
	);
}

#[test]
fn encoded_cmp_matches_stored_order() {
	let room = room_id!("!a:x");
	let cells = ["a", "aa", "b"]
		.into_iter()
		.cartesian_product(["", "a", "aa", "a\u{0}", "\u{10ffff}"])
		.map(cell)
		.collect_vec();

	let by_cmp = cells
		.iter()
		.sorted_by(|a, b| encoded_cmp(a, b))
		.collect_vec();

	let by_bytes = cells
		.iter()
		.sorted_by_cached_key(|state| main_key(room, state))
		.collect_vec();

	assert_eq!(by_cmp, by_bytes, "cells compare in the order their keys are stored");

	let pairs = [
		(("aa", "x"), ("a", "x"), "a type sorts before its prefix"),
		(("t", "aa"), ("t", "a"), "a state key sorts before its prefix"),
		(("t", "a"), ("t", ""), "an empty state key sorts last"),
	];

	for (lesser, greater, message) in pairs {
		assert_eq!(encoded_cmp(&cell(lesser), &cell(greater)), Ordering::Less, "{message}");
	}
}

#[test]
fn name_cmp_orders_names_as_stored() {
	let cases = [
		("aa", "a", Ordering::Less, "a name sorts before its prefix"),
		("a", "", Ordering::Less, "the empty name sorts last"),
		("a", "b", Ordering::Less, "names that differ compare bytewise"),
		("", "", Ordering::Equal, "two empty names are equal"),
	];

	for (a, b, order, message) in cases {
		assert_eq!(name_cmp(a, b), order, "{message}");
	}
}

#[test]
fn current_state_keys_sort_unterminated() {
	let room = room_id!("!a:x");
	let current = |state_key: &str| encoded((room, MEMBER, state_key));
	let history =
		|state_key: &str| encoded::<MainKey<'_>>((room, MEMBER, state_key, Position(1)));

	assert_eq!(
		current("a"),
		concat(&[room.as_bytes(), &[SEP], MEMBER.as_bytes(), &[SEP], b"a"]),
		"a current-state key ends at its state key",
	);

	assert!(current("") < current("a"), "unterminated, empty sorts first");
	assert!(current("a") < current("aa"), "unterminated, shorter sorts first");
	assert!(history("aa") < history("a"), "terminated, longer sorts first");
	assert!(history("a") < history(""), "terminated, empty sorts last");
	assert!(
		history("a").starts_with(&current("a")),
		"a current-state key leads its cell's history",
	);
}

#[test]
fn short_keys_are_refused() {
	let room = room_id!("!a:x");
	let (group, position) = (0xFF00_FF00_FF00_FF00_u64, Position(5));
	let main = encoded::<MainKey<'_>>((room, MEMBER, "@a:x", position));
	let (_, main_without_last) = main.split_last().expect("a key has bytes");
	let main_cuts = [
		encoded((room, MEMBER, "@a:x", Interfix)),
		main_without_last.to_vec(),
		encoded((room, MEMBER, "@a:x")),
		room.as_bytes().to_vec(),
	];

	for cut in &main_cuts {
		assert!(refused::<MainKey<'_>>(cut), "a main key cut to {cut:?} is refused");
	}

	let side_cuts = [
		concat(&[room.as_bytes(), &[SEP], &group.to_be_bytes()[..4]]),
		encoded((room, group)),
	];

	for cut in &side_cuts {
		assert!(refused::<SideKey<'_>>(cut), "a side key cut to {cut:?} is refused");
	}

	let index_cuts = [
		concat(&[room.as_bytes(), &[SEP], &u64::to_be_bytes(!position.0)[..7]]),
		encoded((room, Interfix)),
	];

	for cut in &index_cuts {
		assert!(refused::<IndexKey<'_>>(cut), "an index key cut to {cut:?} is refused");
	}
}

#[test]
fn cell_values() -> Result {
	let event = 0x0102_0304_0506_0708_u64;

	assert!(encode_cell(None).is_empty(), "an absent cell stores nothing");
	assert_eq!(
		encode_cell(Some(event)).as_slice(),
		event.to_be_bytes(),
		"a cell stores its event big-endian",
	);

	assert_eq!(decode_cell(&[])?, None, "an empty value is an absent cell");
	assert_eq!(decode_cell(&event.to_be_bytes())?, Some(event), "eight bytes are the event");
	assert_eq!(decode_cell(&[0; 8])?, Some(0), "eight zero bytes are event zero, not absence");

	for len in [1, 7, 9, 16] {
		assert!(
			decode_cell(&[0; 16][..len]).is_err_and(|error| !error.is_not_found()),
			"a {len}-byte value is refused",
		);
	}

	Ok(())
}

fn concat(parts: &[&[u8]]) -> Vec<u8> { parts.concat() }

fn cell((kind, state_key): (&str, &str)) -> TypeStateKey { (kind.into(), state_key.into()) }

fn main_key(room: &RoomId, (kind, state_key): &TypeStateKey) -> Vec<u8> {
	encoded::<MainKey<'_>>((room, &kind.to_cow_str(), state_key, Position(1)))
}

fn encoded<Key: Serialize>(key: Key) -> Vec<u8> {
	serialize_key(key)
		.expect("a key serializes")
		.to_vec()
}

fn refused<'a, Key: Deserialize<'a>>(key: &'a [u8]) -> bool {
	deserialize_key::<Key>(key).is_err_and(|error| !error.is_not_found())
}
