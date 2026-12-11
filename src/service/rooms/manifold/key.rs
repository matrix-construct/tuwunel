//! Keys of the room-state maps, their prefixes, and the cell value.
//!
//! Every key is a tuple, so the codec writes `0xFF` between its elements, an
//! integer included, and a `u64` as 8 bytes big-endian. A position is stored
//! as its complement so a cell's run reads newest first. The complement of any
//! position below 2^56 starts with `0xFF`, so a position is never an `Option`
//! tail (`deserialize_option` reads a leading `0xFF` as `None`) and never read
//! through `Ignore`, which splits at the first `0xFF`. The position comes last,
//! so a key shorter than its tuple fails to decode in every build.
//!
//! Stored order is bytewise, and `0xFF` outranks every byte of UTF-8, so a type
//! sorts after its own extensions (`m.room.member` after `m.room.member_x`).
//! An empty state key encodes as nothing (`type FF FF position`) and so sorts
//! last within its type; anything that merges or compares cells compares them
//! in this order, [`encoded_cmp`].

#[cfg(test)]
mod tests;

use std::cmp::Ordering;

use ruma::RoomId;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tuwunel_core::{Result, arrayvec::ArrayVec, utils::u64_from_bytes};
use tuwunel_database::{Interfix, KeyBuf, serialize_key};
use tuwunel_matrix::{ShortEventId, TypeStateKey};

/// A version's position, stored as its complement so the newest sorts first.
///
/// The derived order is the logical one, oldest first, which is the reverse of
/// the stored bytes.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Position(
	/// The position itself; only its stored form is complemented.
	pub u64,
);

/// A main-map key: the room, event type, state key and position.
///
/// Stored as `room FF type FF state_key FF position`, so each cell's versions
/// form one run, newest first.
pub type MainKey<'a> = (&'a RoomId, &'a str, &'a str, Position);

/// A side-map key: the room, group, event type, state key and position.
///
/// The group is the position of its first version, stored plain, so a room's
/// groups sort oldest first and each holds its cells together.
pub type SideKey<'a> = (&'a RoomId, u64, &'a str, &'a str, Position);

/// An index-map key: the room and position.
///
/// A room's rows read newest version first.
pub type IndexKey<'a> = (&'a RoomId, Position);

/// A current state cell's key holds the room, event type and state key, with
/// no position.
///
/// Its last field has no terminator, so decoding cannot tell a missing state
/// key from an empty one; a reader checks the separators first.
pub type CurrentKey<'a> = (&'a RoomId, &'a str, &'a str);

/// A room's current version row is keyed by the room and a separator.
///
/// It sorts before every cell of the room's current state.
pub type CurrentVersionKey<'a> = (&'a RoomId, Interfix);

/// The prefix of a room's keys in the main, side and index maps.
///
/// Its trailing separator keeps a scan within the room, so `!a:x` never takes
/// the keys of `!a:x.y`.
pub type RoomPrefix<'a> = (&'a RoomId, Interfix);

/// The prefix of a room's main-map keys of one event type.
///
/// Its trailing separator keeps a scan within the type, so `m.room.member`
/// never takes the keys of `m.room.member_x`.
pub type TypePrefix<'a> = (&'a RoomId, &'a str, Interfix);

/// The prefix of one cell's run in the main map.
///
/// The run holds the cell's versions newest first and ends at its key for
/// position zero, where a scan skipping the run seeks.
pub type RunPrefix<'a> = (&'a RoomId, &'a str, &'a str, Interfix);

/// The prefix of one group's keys in the side map.
///
/// The group's eight bytes are fixed, so its keys never mix with another's.
pub type GroupPrefix<'a> = (&'a RoomId, u64, Interfix);

/// The prefix of one group's side-map keys of one event type.
///
/// Its trailing separator keeps a scan within the type, as [`TypePrefix`]'s
/// does.
pub type GroupTypePrefix<'a> = (&'a RoomId, u64, &'a str, Interfix);

/// The prefix of one cell's run within a group in the side map.
///
/// The run holds the cell's versions in that group, newest first.
pub type GroupRunPrefix<'a> = (&'a RoomId, u64, &'a str, &'a str, Interfix);

/// A cell's value at a version: its event, or nothing when the cell is absent
/// there.
///
/// The bound is exact: a value is empty or holds one event.
pub type CellValue = ArrayVec<u8, { size_of::<ShortEventId>() }>;

impl Serialize for Position {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_u64(!self.0)
	}
}

impl<'de> Deserialize<'de> for Position {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		u64::deserialize(deserializer).map(|stored| Self(!stored))
	}
}

/// Encodes a cell's value: its event big-endian, or nothing when it is absent.
///
/// Absence is the empty value, never event zero, so no event stands for it.
#[must_use]
pub fn encode_cell(event: Option<ShortEventId>) -> CellValue {
	event
		.map(ShortEventId::to_be_bytes)
		.map(CellValue::from)
		.unwrap_or_default()
}

/// Decodes a cell's value: absent when empty, else exactly one event.
///
/// An empty value is an absent cell, never event zero.
///
/// # Errors
///
/// A value that is neither empty nor eight bytes long.
pub fn decode_cell(value: &[u8]) -> Result<Option<ShortEventId>> {
	match value {
		| [] => Ok(None),
		| event => u64_from_bytes(event).map(Some),
	}
}

/// Orders cells as their keys are stored: `type FF state_key FF`, bytewise.
///
/// This is neither the tuple's order nor string order: a type sorts after its
/// own extensions, and an empty state key last within its type.
#[must_use]
pub fn encoded_cmp((a_type, a_key): &TypeStateKey, (b_type, b_key): &TypeStateKey) -> Ordering {
	cell_cmp((&a_type.to_cow_str(), a_key), (&b_type.to_cow_str(), b_key))
}

/// Orders cells named by borrowed types and state keys as `encoded_cmp` does.
///
/// Types compare first; within a type a state key sorts after its extensions,
/// so the empty key sorts last.
#[must_use]
pub fn cell_cmp((a_type, a_key): (&str, &str), (b_type, b_key): (&str, &str)) -> Ordering {
	name_cmp(a_type, b_type).then_with(|| name_cmp(a_key, b_key))
}

/// Orders two names as their keys store them, each followed by `0xFF`.
///
/// No UTF-8 byte reaches `0xFF`, so of two names where one extends the other,
/// the shorter sorts last.
#[must_use]
pub fn name_cmp(a: &str, b: &str) -> Ordering {
	let (a, b) = (a.as_bytes(), b.as_bytes());
	let len = a.len().min(b.len());

	a[..len]
		.cmp(&b[..len])
		.then_with(|| b.len().cmp(&a.len()))
}

/// Serializes a manifold key or prefix.
///
/// The codec refuses no tuple of room ids, names, integers, positions and
/// `Interfix`, so a failure is a defect and panics.
pub(super) fn key_buf<K: Serialize>(key: K) -> KeyBuf {
	serialize_key(key).expect("a manifold key always serializes")
}
