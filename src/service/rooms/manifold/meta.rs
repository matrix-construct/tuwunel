//! The meta map's rows: where each state version sits, and each side group's
//! tail.
//!
//! A version's meta row is keyed by its state hash and written once, with the
//! version; it names the room and whether the version is on the room's chain or
//! in a side group over a chain position. Its value is a tag, then a side
//! version's group and anchor as 8 bytes big-endian each, then the room id, so
//! every fixed field reads by offset. A group's tail row shares the map under
//! the group id and a `0xFF` separator, so a point read of a state hash never
//! meets one, and a group with no tail row has its own id as its tail.

#[cfg(test)]
mod tests;

use std::iter::once;

use ruma::RoomId;
use tuwunel_core::{
	Err, Error, Result, err, implement,
	smallvec::SmallVec,
	utils::{str_from_bytes, u64_from_bytes},
};
use tuwunel_database::{Interfix, SEP};

use crate::rooms::short::ShortStateHash;

/// A meta row's value as written.
///
/// Inline for a side version of a version-12 room, whose id is 44 bytes.
pub type Value = SmallVec<[u8; INLINE_BYTES]>;

/// A tail row's key: the group id, then a separator.
///
/// It encodes as 9 bytes, the group id then `0xFF`, so it never equals a
/// version's 8-byte key, not even that of the version whose hash the group id
/// shares.
pub type TailKey = (u64, Interfix);

/// What a meta row says of a state version, borrowing the room id from the
/// value.
///
/// A copy of it still borrows the value, so one decoded from a cursor's row is
/// used before the cursor's next step, or decoded again from bytes the caller
/// owns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Meta<'a> {
	/// The room whose state the version is.
	pub room_id: &'a RoomId,

	/// Where the version sits among the room's versions.
	pub kind: Kind,
}

/// Where a state version sits: on its room's chain, or in a side group over a
/// chain version.
///
/// A chain version needs nothing more, as its state hash is its position; a side
/// version names its group and the chain position it overlays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
	/// On the room's chain, at the position its state hash names.
	Chain,

	/// In a side group, over a position on the room's chain.
	Side {
		/// The group's id, its first version's position.
		group: u64,

		/// The chain position the group's versions overlay.
		anchor: u64,
	},
}

/// A meta map key as a walk reads it: a version's meta row or a group's tail
/// row.
///
/// A walk over the map meets both; a point read of a state hash meets only the
/// version's row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
	/// A state version's meta row, keyed by its state hash.
	Version(ShortStateHash),

	/// A side group's tail row, keyed by the group's id.
	Tail(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Tag {
	Chain,
	Side,
}

const CHAIN: u8 = 0x00;
const SIDE: u8 = 0x01;
const INLINE_BYTES: usize = 64;

/// Reads a meta row's value.
///
/// The tag fixes how many bytes precede the room id, so a value cut inside them
/// is refused rather than read with the room id's bytes as a position.
///
/// # Errors
///
/// A value with no tag or an unknown one, cut inside a side version's group or
/// anchor, or whose remainder is not a room id.
#[implement(Meta, generics = "<'a>", params = "<'a>")]
pub fn decode(value: &'a [u8]) -> Result<Self> {
	let (&tag, rest) = value
		.split_first()
		.ok_or_else(|| err!(Database("A meta row is empty.")))?;

	let (kind, room_id) = match Tag::try_from(tag)? {
		| Tag::Chain => (Kind::Chain, rest),
		| Tag::Side => split_side(rest)?,
	};

	let room_id = str_from_bytes(room_id)?.try_into()?;

	Ok(Self { room_id, kind })
}

/// Encodes a meta row's value: the tag, a side version's group and anchor,
/// then the room id.
///
/// The row is written once, in the batch that creates its version, and never
/// rewritten.
#[implement(Meta, params = "<'_>")]
#[must_use]
pub fn encode(&self) -> Value {
	let (tag, fixed) = match self.kind {
		| Kind::Chain => (Tag::Chain, None),
		| Kind::Side { group, anchor } => (Tag::Side, Some([group, anchor])),
	};

	let positions = fixed
		.into_iter()
		.flatten()
		.flat_map(u64::to_be_bytes);

	once(u8::from(tag))
		.chain(positions)
		.chain(self.room_id.as_bytes().iter().copied())
		.collect()
}

/// Reads a meta map key, telling a state hash from a group's tail by its
/// length and last byte.
///
/// A 9-byte key ending in any byte but the separator is no tail, and is refused
/// rather than read as one.
///
/// # Errors
///
/// A key that is neither 8 bytes nor 8 bytes and the separator.
#[implement(Key)]
pub fn decode(key: &[u8]) -> Result<Self> {
	match key.split_first_chunk() {
		| Some((hash, [])) => Ok(Self::Version(u64::from_be_bytes(*hash))),
		| Some((group, [SEP])) => Ok(Self::Tail(u64::from_be_bytes(*group))),
		| _ => Err!(Database("A meta map key is neither a state hash nor a group's tail.")),
	}
}

/// Encodes a group's tail position as its tail row's value.
///
/// The position is stored as is, not complemented, as nothing reads tail rows in
/// order.
#[must_use]
pub fn encode_tail(position: u64) -> [u8; 8] { position.to_be_bytes() }

/// Reads a tail row's value.
///
/// Only a found row comes here: a group with no tail row has its own id as its
/// tail, while a value of the wrong length is an error for the caller to raise.
///
/// # Errors
///
/// A value of any length but 8 bytes.
pub fn decode_tail(value: &[u8]) -> Result<u64> { u64_from_bytes(value) }

impl From<Tag> for u8 {
	fn from(tag: Tag) -> Self {
		match tag {
			| Tag::Chain => CHAIN,
			| Tag::Side => SIDE,
		}
	}
}

impl TryFrom<u8> for Tag {
	type Error = Error;

	fn try_from(tag: u8) -> Result<Self> {
		match tag {
			| CHAIN => Ok(Self::Chain),
			| SIDE => Ok(Self::Side),
			| tag => Err!(Database("No state version kind has the meta tag {tag:#04x}.")),
		}
	}
}

fn split_side(bytes: &[u8]) -> Result<(Kind, &[u8])> {
	let (group, rest) = split_position(bytes)?;
	let (anchor, rest) = split_position(rest)?;

	Ok((Kind::Side { group, anchor }, rest))
}

fn split_position(bytes: &[u8]) -> Result<(u64, &[u8])> {
	bytes
		.split_first_chunk()
		.map(|(position, rest)| (u64::from_be_bytes(*position), rest))
		.ok_or_else(|| err!(Database("A meta row is cut inside a side version's positions.")))
}
