//! The bytes of an obligation: its key, its lane, and its values.
//!
//! A key is the room's short id, the effect's tag, then the event's count as
//! its pdu id carries it, eight bytes for a normal count and sixteen for a
//! backfilled one. So a room's records for one effect are one run of keys, a
//! lane, in the room's timeline order, backfilled events first.

use std::{array::from_fn, iter::once};

use tuwunel_core::{
	Err, Error, Result,
	arrayvec::ArrayVec,
	err, implement,
	smallvec::SmallVec,
	utils::{BoolExt, u64_from_bytes},
};
use tuwunel_matrix::pdu::{PduCount, RawPduId};

use crate::rooms::short::{ShortRoomId, ShortStateHash};

/// A record's key; a backfilled event's is the longest.
///
/// Seventeen bytes for a normal event's record, twenty-five for a backfilled
/// one's, inline either way.
pub type Key = ArrayVec<u8, KEY_MAX>;

/// The prefix every key of one lane shares.
///
/// The room's short id, big-endian, then the tag: seeking to it finds the
/// lane's oldest record.
pub type Prefix = [u8; PREFIX_LEN];

/// A parked record's value: its head, then the record's own value.
///
/// Inline up to the widest value assigned so far, a federation record's
/// audience and room state.
pub type Parked = SmallVec<[u8; PARKED_INLINE]>;

/// A federation record's value: its audience, then the room state it names.
///
/// The audience is one byte and the state its handle, eight bytes big-endian,
/// left out of a record naming none.
pub type FederationValue = ArrayVec<u8, FEDERATION_LEN>;

/// An appservice record's value: the room state it names.
///
/// The state is its handle, eight bytes big-endian; a record naming none is
/// empty.
pub type AppserviceValue = ArrayVec<u8, STATE_LEN>;

type PduIdBytes = ArrayVec<u8, PDU_ID_MAX>;

/// One room's records for one effect, the run of keys sharing a prefix.
///
/// Records join a lane in their events' count order, so draining it from its
/// prefix meets them oldest first.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Lane {
	/// The room's short id, which a rejoin after deletion replaces.
	pub shortroomid: ShortRoomId,

	/// The effect's tag, kept as stored so a lane this build cannot run is
	/// still told apart from its neighbours.
	pub tag: u8,
}

/// The work a record asks for, carried as its key's tag.
///
/// A tag this build does not know belongs to a newer build's effect. Its
/// records are left in place, and go with their room.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
	/// Indexes the event's words for search, from its row as the run reads it.
	Search,

	/// Queues the event for its record's [`Audience`] in the room state the
	/// record names, or as the room is when the record runs if it names none.
	Federation,

	/// Queues the event for the appservices it concerns.
	///
	/// The registry and the room's aliases are read as they are when the record
	/// runs, and the room's membership in the room state the record names, for
	/// which the membership index answers while the room is still in it. A record
	/// naming none, or one of a purged room, reads the membership as it is when
	/// the record runs too.
	Appservice,

	/// Under the room's state lock, records the standing replies of an event
	/// that became eligible to root a thread when it was redacted.
	///
	/// The record is keyed by the root, and its value is the count of the
	/// redaction whose rewrite seeded it ([`adoption_gate`]).
	AdoptReplies,

	/// Asks for nothing: running it commits its own delete alone.
	///
	/// Nothing in the server stages one; it exercises the runner end to end.
	Probe,
}

/// The servers a federation record's event goes to, the first byte of the
/// record's value.
///
/// Ours is never among them. Each producer's choice is kept in the record, as
/// two events alike in every field can still need different audiences.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Audience {
	/// The room's servers, as an inbound handshake's event or a countersigned
	/// invite goes out.
	Room,

	/// The room's servers and the server of the user a member event targets,
	/// so the server of a kicked or banned member learns of it.
	RoomAndTarget,
}

/// The tags assigned to effects, each kept for good once assigned.
///
/// Zero is never assigned, so no record's tag is zero. A tag is reserved here
/// before its effect runs, and [`Effect`] gains the effect when it does.
pub mod tag {
	/// Identifies a pending search-index update for an event.
	///
	/// Keep this value fixed while stored search records may still exist.
	pub const SEARCH: u8 = 1;

	/// Identifies a pending handoff of an event to the federation queue.
	///
	/// Keep this value fixed while stored federation records may still exist.
	pub const FEDERATION: u8 = 2;

	/// Identifies a pending handoff of an event to the appservices it
	/// concerns.
	///
	/// Keep this value fixed while stored appservice records may still exist.
	pub const APPSERVICE: u8 = 3;

	/// Identifies a pending adoption of a redacted root's thread replies.
	///
	/// Keep this value fixed while stored adoption records may still exist.
	pub const ADOPT_REPLIES: u8 = 4;

	/// The probe, which this build runs.
	pub const PROBE: u8 = 0xFF;
}

const SHORTROOMID_LEN: usize = size_of::<ShortRoomId>();
const PREFIX_LEN: usize = SHORTROOMID_LEN + 1;
const PDU_ID_MAX: usize = 24;
const KEY_MAX: usize = PDU_ID_MAX + 1;
const STATE_LEN: usize = size_of::<ShortStateHash>();
const FEDERATION_LEN: usize = 1 + STATE_LEN;

/// The width in bytes of a parked record's value head.
///
/// The head is when the record is next due and its failed attempts; the
/// record's own value follows it.
pub const PARKED_HEAD: usize = size_of::<u64>() + size_of::<u32>();

const PARKED_INLINE: usize = PARKED_HEAD + FEDERATION_LEN;

impl Effect {
	/// Every effect this build runs.
	///
	/// A purge deletes an event's records for each, as only their keys can be
	/// computed.
	pub const ALL: &'static [Self] = &[
		Self::Search,
		Self::Federation,
		Self::Appservice,
		Self::AdoptReplies,
		Self::Probe,
	];
}

impl From<Effect> for u8 {
	fn from(effect: Effect) -> Self {
		match effect {
			| Effect::Search => tag::SEARCH,
			| Effect::Federation => tag::FEDERATION,
			| Effect::Appservice => tag::APPSERVICE,
			| Effect::AdoptReplies => tag::ADOPT_REPLIES,
			| Effect::Probe => tag::PROBE,
		}
	}
}

impl TryFrom<u8> for Effect {
	type Error = Error;

	fn try_from(tag: u8) -> Result<Self> {
		Self::from_tag(tag)
			.ok_or_else(|| err!(Database("No effect has the obligation tag {tag}.")))
	}
}

/// The effect tagged `tag`, when this build knows it.
#[implement(Effect)]
#[must_use]
pub fn from_tag(tag: u8) -> Option<Self> {
	match tag {
		| tag::SEARCH => Some(Self::Search),
		| tag::FEDERATION => Some(Self::Federation),
		| tag::APPSERVICE => Some(Self::Appservice),
		| tag::ADOPT_REPLIES => Some(Self::AdoptReplies),
		| tag::PROBE => Some(Self::Probe),
		| _ => None,
	}
}

/// The effect the lane's records ask for, when this build knows it.
#[implement(Lane)]
#[inline]
#[must_use]
pub fn effect(&self) -> Option<Effect> { Effect::from_tag(self.tag) }

/// The prefix of the next lane in key order, or `None` past the last one.
///
/// Past tag `0xFF` it is the next room's first tag, so seeking to it skips
/// every key of this lane however many it holds.
#[implement(Lane)]
#[must_use]
pub fn successor(&self) -> Option<Prefix> {
	let next = |tag| Self { tag, ..*self };
	let first = |shortroomid| Self { shortroomid, tag: 0 };

	self.tag
		.checked_add(1)
		.map(next)
		.or_else(|| self.shortroomid.checked_add(1).map(first))
		.as_ref()
		.map(Self::prefix)
}

/// The prefix of the lane's keys.
#[implement(Lane)]
#[must_use]
pub fn prefix(&self) -> Prefix {
	let shortroomid = self.shortroomid.to_be_bytes();

	from_fn(|i| shortroomid.get(i).copied().unwrap_or(self.tag))
}

/// The key a pass over the lane starts from, before its oldest record.
///
/// Every key of the lane extends its prefix, so a seek to it meets the lane's
/// oldest record first.
#[implement(Lane)]
#[must_use]
pub fn head(&self) -> Key { self.prefix().into_iter().collect() }

/// The key of the record asking for the effect tagged `tag` on `pdu_id`.
///
/// The pdu id's count bytes follow the tag unchanged, so a lane keeps its
/// events' timeline order.
#[must_use]
pub fn encode(pdu_id: &RawPduId, tag: u8) -> Key {
	let (shortroomid, count) = pdu_id.as_bytes().split_at(SHORTROOMID_LEN);

	shortroomid
		.iter()
		.chain(once(&tag))
		.chain(count)
		.copied()
		.collect()
}

/// Splits a key into its lane and its event's pdu id.
///
/// # Panics
///
/// On a key of any length but a record's: 17 bytes for a normal event, 25 for
/// a backfilled one.
#[must_use]
pub fn decode(key: &[u8]) -> (Lane, RawPduId) {
	let lane = lane(key);
	let (shortroomid, rest) = key.split_at(SHORTROOMID_LEN);
	let pdu_id: PduIdBytes = shortroomid
		.iter()
		.chain(rest.iter().skip(1))
		.copied()
		.collect();

	(lane, RawPduId::from(pdu_id.as_slice()))
}

/// The lane a key belongs to.
///
/// It reads only the key's first nine bytes, the room and the tag.
///
/// # Panics
///
/// On a key too short to hold a room and a tag.
#[must_use]
pub fn lane(key: &[u8]) -> Lane {
	let (shortroomid, rest) = key
		.split_first_chunk()
		.expect("an obligation key leads with its room");

	let tag = rest
		.first()
		.copied()
		.expect("an obligation key carries its effect");

	Lane {
		shortroomid: ShortRoomId::from_be_bytes(*shortroomid),
		tag,
	}
}

/// The count whose retirement a record of `pdu_id` waits for.
///
/// It is the event's own count, or for a backfilled event the positive count
/// allocated to it, of which its position is the negation.
#[must_use]
pub fn gate(pdu_id: &RawPduId) -> u64 {
	match pdu_id.pdu_count() {
		| PduCount::Normal(count) => count,
		| PduCount::Backfilled(count) => count.unsigned_abs(),
	}
}

/// The value of an adopt-replies record seeded under `count`, which
/// [`adoption_gate`] reads back.
///
/// `count` is the seeding redaction's, while the record's key names the root
/// whose replies it adopts.
#[inline]
#[must_use]
pub fn adoption(count: u64) -> [u8; 8] { count.to_be_bytes() }

/// The count an adopt-replies record waits for: that of the redaction whose
/// rewrite seeded it, eight bytes big-endian.
///
/// A later seed for the same root overwrites the value with its own, larger
/// count, and only the surviving count is tested. That suffices because a
/// producer stages a root's seed under its room's state lock and retires the
/// seed's count before releasing the lock, so an earlier seed's count has
/// retired before a later seed is written. A root's record can also wait
/// parked: a run then waits until each row's gate has retired, and deletes both
/// rows together.
///
/// # Panics
///
/// On a value of any width but eight bytes.
#[must_use]
pub fn adoption_gate(value: &[u8]) -> u64 {
	u64_from_bytes(value).expect("an adopt-replies value is eight bytes")
}

impl From<Audience> for u8 {
	fn from(audience: Audience) -> Self {
		match audience {
			| Audience::Room => 0,
			| Audience::RoomAndTarget => 1,
		}
	}
}

/// The value of a record handing its event to `audience` in the room state
/// `version`, which [`audience`] reads back.
///
/// With no state, as in a room that has none, the value is the audience's byte
/// alone, as it is in a record staged before records named their state.
#[must_use]
pub fn federation(audience: Audience, version: Option<ShortStateHash>) -> FederationValue {
	once(audience.into())
		.chain(state_bytes(version))
		.collect()
}

/// The audience a federation record's value names, and the room state it names,
/// if any.
///
/// The value is the record's own, a parked record's head already stripped.
///
/// # Panics
///
/// On a value of any width but one byte or nine, or a first byte naming no
/// audience.
#[must_use]
pub fn audience(value: &[u8]) -> (Audience, Option<ShortStateHash>) {
	let (&audience, version) = value
		.split_first()
		.expect("a federation value leads with its audience");

	let audience = Audience::try_from(audience).expect("a federation value names an audience");
	let version = named_state(version, "a federation value is one byte, or nine");

	(audience, version)
}

impl TryFrom<u8> for Audience {
	type Error = Error;

	fn try_from(byte: u8) -> Result<Self> {
		match byte {
			| 0 => Ok(Self::Room),
			| 1 => Ok(Self::RoomAndTarget),
			| _ => Err!(Database("No audience has the federation value {byte}.")),
		}
	}
}

/// The value of an appservice record naming the room state `version`, which
/// [`appservice_state`] reads back: its handle, or nothing.
///
/// With no state, as in a room that has none, the value is empty, as it is in a
/// record staged before records named their state.
#[must_use]
pub fn appservice(version: Option<ShortStateHash>) -> AppserviceValue {
	state_bytes(version).collect()
}

/// The room state an appservice record's value names, if any.
///
/// The value is the record's own, a parked record's head already stripped.
///
/// # Panics
///
/// If `value` is neither empty nor eight bytes long.
#[must_use]
pub fn appservice_state(value: &[u8]) -> Option<ShortStateHash> {
	named_state(value, "an appservice value is empty, or eight bytes")
}

fn state_bytes(version: Option<ShortStateHash>) -> impl Iterator<Item = u8> {
	version.into_iter().flat_map(u64::to_be_bytes)
}

fn named_state(bytes: &[u8], widths: &str) -> Option<ShortStateHash> {
	bytes
		.is_empty()
		.is_false()
		.then(|| u64_from_bytes(bytes).expect(widths))
}

/// The value of a parked record.
///
/// When it is next due, in Unix milliseconds, and its failed attempts, both
/// big-endian, then the record's own value.
#[must_use]
pub fn park(due: u64, attempts: u32, value: &[u8]) -> Parked {
	due.to_be_bytes()
		.into_iter()
		.chain(attempts.to_be_bytes())
		.chain(value.iter().copied())
		.collect()
}

/// Splits a parked record's value into when it is due, its attempts, and the
/// record's own value, borrowed from `parked`.
///
/// # Panics
///
/// On a value shorter than its twelve-byte head.
#[must_use]
pub fn unpark(parked: &[u8]) -> (u64, u32, &[u8]) {
	let (due, rest) = parked
		.split_first_chunk()
		.expect("a parked value leads with when it is due");

	let (attempts, value) = rest
		.split_first_chunk()
		.expect("a parked value carries its attempts");

	(u64::from_be_bytes(*due), u32::from_be_bytes(*attempts), value)
}
