use ruma::{RoomId, room_id};
use tuwunel_core::Result;
use tuwunel_database::{Interfix, serialize_key};

use super::{Key, Kind, Meta, TailKey, decode_tail, encode_tail};

/// A side group's id, with `0xFF` bytes in it.
///
/// A decoder splitting at the separator would cut a value short at such a byte,
/// so a round trip through it shows the decoder reads by offset.
const GROUP: u64 = 0xFF00_FF00_FF00_FF00;

/// A chain position for a group to overlay, distinct from `GROUP` and from its
/// reversal byte for byte, so a swap, a little-endian read, or both, shows.
///
/// Its last byte is `0xFF`, as a tail key's is: an 8-byte key ending in `0xFF`
/// must still decode as a version.
const ANCHOR: u64 = 0x01FF_02FF_03FF_04FF;

/// How many times a long room id repeats `a`.
///
/// The id is `!`, these bytes, then `:x`, 303 bytes in all: past a value's
/// inline buffer, and past the 255 bytes ruma bounds an id by unless its
/// compatibility features are on.
const LONG: usize = 300;

/// Each of these follows a meta row's fixed fields but is not a room id.
///
/// Nothing, no sigil, a NUL, then bytes that are not UTF-8.
const NOT_ROOM_IDS: [&[u8]; 4] = [b"", b"abc", b"!a\0b:x", &[b'!', 0xC0, b':', b'x']];

#[test]
fn chain_bytes() -> Result {
	let long = long_room_id();

	for room_id in [v12(), room_id!("!a:x"), room(&long)?] {
		let meta = Meta { room_id, kind: Kind::Chain };
		let value = meta.encode();

		assert_eq!(
			value.as_slice(),
			concat(&[&[0x00], room_id.as_bytes()]),
			"the chain tag, then the room id",
		);

		assert_eq!(Meta::decode(&value)?, meta, "a chain row of {room_id} decodes equal");
	}

	let spilled = Meta { room_id: room(&long)?, kind: Kind::Chain };

	assert!(spilled.encode().spilled(), "a long room id spills the inline buffer");

	Ok(())
}

#[test]
fn side_bytes() -> Result {
	let long = long_room_id();
	let kind = Kind::Side { group: GROUP, anchor: ANCHOR };

	for room_id in [v12(), room(&long)?] {
		let meta = Meta { room_id, kind };
		let value = meta.encode();

		assert_eq!(
			value.as_slice(),
			concat(&[&[0x01], &positions(), room_id.as_bytes()]),
			"the side tag, the group and anchor big-endian, then the room id",
		);

		assert_eq!(Meta::decode(&value)?, meta, "a side row of {room_id} decodes equal");
	}

	let v12 = Meta { room_id: v12(), kind };

	assert!(!v12.encode().spilled(), "a version-12 room's side row stays inline");

	Ok(())
}

#[test]
fn cut_fixed_fields_are_refused() {
	let positions = positions();

	assert!(refused(Meta::decode(&[])), "an empty value is refused");

	for len in 0..=positions.len() {
		let cut = concat(&[&[0x01], &positions[..len]]);

		assert!(refused(Meta::decode(&cut)), "a side tag and {len} bytes alone are refused");
	}

	for len in 0..positions.len() {
		let cut = concat(&[&[0x01], &positions[..len], b"!a:x"]);

		assert!(refused(Meta::decode(&cut)), "{len} bytes cut before a room id are refused");
	}
}

#[test]
fn unknown_tags_are_refused() {
	let positions = positions();
	let room_id = v12().as_bytes();

	for tag in 0x02..=u8::MAX {
		let chain = concat(&[&[tag], room_id]);
		let side = concat(&[&[tag], &positions, room_id]);

		assert!(refused(Meta::decode(&chain)), "{tag:#04x} before a room id is refused");
		assert!(refused(Meta::decode(&side)), "{tag:#04x} before a side row's fields is refused");
	}
}

#[test]
fn remainders_that_are_not_room_ids_are_refused() {
	let positions = positions();
	let relabelled = concat(&[&[0x00], &positions, v12().as_bytes()]);

	for remainder in NOT_ROOM_IDS {
		let chain = concat(&[&[0x00], remainder]);
		let side = concat(&[&[0x01], &positions, remainder]);

		assert!(refused(Meta::decode(&chain)), "a chain row of {remainder:x?} is refused");
		assert!(refused(Meta::decode(&side)), "a side row of {remainder:x?} is refused");
	}

	assert!(refused(Meta::decode(&relabelled)), "a side row under the chain tag is refused");
}

#[test]
fn tail_rows() -> Result {
	let key: TailKey = (GROUP, Interfix);
	let tail = encode_tail(ANCHOR);

	assert_eq!(
		serialize_key(key)?.as_slice(),
		concat(&[&GROUP.to_be_bytes(), &[0xFF]]),
		"a tail key is the group's id, then the separator",
	);

	assert_eq!(tail, ANCHOR.to_be_bytes(), "a tail is its position big-endian, uncomplemented");
	assert_eq!(decode_tail(&tail)?, ANCHOR, "a tail decodes equal");
	assert!(refused(decode_tail(&tail[..7])), "a tail of 7 bytes is refused");
	assert!(refused(decode_tail(&concat(&[&tail, &[0x00]]))), "a tail of 9 bytes is refused");

	Ok(())
}

#[test]
fn keys_distinguish_versions_from_tails() -> Result {
	let group = GROUP.to_be_bytes();
	let hash = ANCHOR.to_be_bytes();
	let tail = serialize_key((GROUP, Interfix))?;
	let wrong_separator = concat(&[&group, &[0x00]]);
	let two_separators = concat(&[&group, &[0xFF, 0xFF]]);

	assert_eq!(Key::decode(&hash)?, Key::Version(ANCHOR), "8 bytes are a state hash");
	assert_eq!(Key::decode(&tail)?, Key::Tail(GROUP), "a tail key is its group's tail");

	assert!(refused(Key::decode(&[])), "an empty key is refused");
	assert!(refused(Key::decode(&hash[..7])), "7 bytes are refused");
	assert!(refused(Key::decode(&wrong_separator)), "9 bytes ending 0x00 are refused");
	assert!(refused(Key::decode(&two_separators)), "10 bytes ending 0xFF are refused");

	Ok(())
}

/// A version-12 room's id, which names no server.
///
/// It is 44 bytes, so a side row of it, 61 bytes, fits the inline buffer.
fn v12() -> &'static RoomId { room_id!("!-HH3sxQGfqUqDC6KpDhKmpQuC2xuCnHBvGewVIrkkBk") }

fn long_room_id() -> String { format!("!{}:x", "a".repeat(LONG)) }

fn room(id: &str) -> Result<&RoomId> { Ok(id.try_into()?) }

fn positions() -> Vec<u8> { concat(&[&GROUP.to_be_bytes(), &ANCHOR.to_be_bytes()]) }

fn concat(parts: &[&[u8]]) -> Vec<u8> { parts.concat() }

/// Whether a decode failed, and not as not found.
///
/// A malformed row is no missing one, so its error must not read as a miss.
fn refused<T>(result: Result<T>) -> bool { result.is_err_and(|error| !error.is_not_found()) }
