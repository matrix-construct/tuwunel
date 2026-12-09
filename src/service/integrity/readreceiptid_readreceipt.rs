//! Leftover rows in `readreceiptid_readreceipt`.
//!
//! A key is a room id, a stream count and a user id, then a thread kind on any row
//! written since receipts became thread-aware. An older writer could leave a user's
//! previous receipt behind, and a row it stored under a key ending at its user can
//! still name a thread in its receipt, which every row now keeps in its key.

use std::{fmt, str::from_utf8};

use futures::{Stream, TryStreamExt};
use ruma::{RoomId, UserId, events::receipt::ReceiptEventContent};
use serde::Deserialize;
use tuwunel_core::{
	Result,
	smallstr::SmallString,
	utils::{ReadyExt, TryReadyExt},
};
use tuwunel_database::{KeyBuf, SEP};

use super::{Check, Report, ScanExt, leading_json, tally};
use crate::Services;

type Id = SmallString<[u8; 48]>;
type Holder = (Id, Id);
type HolderRef<'a> = (&'a RoomId, &'a UserId);
type Row<'a> = (&'a RoomId, &'a UserId, Thread);

/// A row as the walk reads it: the stored key and value, and what they hold.
///
/// The stored bytes travel with the parse, since a key that does not parse is
/// still reported by its bytes and a receipt to move is carried as stored.
type StoredRow<'a> = (&'a [u8], &'a [u8], Option<Row<'a>>);

/// The stored receipt, carried so the repair writes it back under its thread's
/// key.
type Value = Box<[u8]>;

const COUNT: usize = size_of::<u64>();

pub(super) static CHECK: Check = Check {
	name: "read-receipts",
	about: "Receipt keys read back, threads kept in the key, and no unthreaded row repeated",
	quiescent: false,
	walk: |services, limit| tally(scan(services), limit),
};

/// A `readreceiptid_readreceipt` row the check reports.
///
/// A row from before thread-aware receipts ends at its user. An unthreaded one
/// directly after an unthreaded one of the same room and user is an entry its
/// writer failed to delete, and one whose receipt names a thread lacks that thread
/// in its key.
pub enum Finding {
	/// The row repeats the room and user of the row before it.
	Repeated {
		/// The stored key.
		key: KeyBuf,

		/// The room of both rows.
		room_id: Id,

		/// The user of both rows.
		user_id: Id,
	},

	/// A receipt naming a thread under a key that ends at its user.
	Unkeyed {
		/// The stored key.
		key: KeyBuf,

		/// The stored receipt.
		value: Value,

		/// The room of the row.
		room_id: Id,

		/// The user of the row.
		user_id: Id,

		/// The thread the receipt names.
		thread: Id,
	},

	/// The key does not split into a room, a count and a user.
	Unparsable {
		/// The stored key.
		key: KeyBuf,
	},
}

/// Where a row records the thread its receipt applies to.
enum Thread {
	/// The kind follows the user in the key.
	Keyed,

	/// The key ends at the user and the receipt names no thread.
	Unthreaded,

	/// The key ends at the user and the receipt names this thread.
	Unkeyed(Id),
}

/// The receipts a row holds, as the writer stored its event.
#[derive(Deserialize)]
struct Stored {
	content: ReceiptEventContent,
}

/// Streams each repeated row, each receipt naming a thread outside its key, and
/// each key that cannot be read.
///
/// Only adjacent rows are compared, in key order, and the first row of a run is
/// taken as the keeper. A row recording a thread, in its key or only in its
/// receipt, is never a repeat and ends a run, and a kind-less row whose receipt
/// names a thread is reported as unkeyed. A keyed row at the same count as a
/// kind-less row before it does not make that row a repeat. An unreadable key
/// breaks adjacency, so the rows either side of it are not called repeats.
#[tracing::instrument(level = "trace", skip_all)]
pub fn scan(services: &Services) -> impl Stream<Item = Result<Finding>> + Send + '_ {
	services.db["readreceiptid_readreceipt"]
		.raw_scan()
		.scanned(&services.server)
		.map_ok(|(key, value)| (key, value, parse(key, value)))
		.ready_scan(None, |last, result| {
			result
				.map(|row| (advance(last, unthreaded(&row)), row))
				.into()
		})
		.ready_try_filter_map(|(repeated, row)| Ok(finding(row, repeated)))
}

impl Report for Finding {
	fn kind(&self) -> &'static str {
		match self {
			| Self::Repeated { .. } => "repeated-receipt",
			| Self::Unkeyed { .. } => "unkeyed-thread",
			| Self::Unparsable { .. } => "unparsable-key",
		}
	}
}

impl fmt::Display for Finding {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			| Self::Repeated { room_id, user_id, .. } => {
				write!(f, "repeated receipt of {user_id} in {room_id}")
			},
			| Self::Unkeyed { room_id, user_id, thread, .. } => {
				write!(
					f,
					"receipt of {user_id} in {room_id} names thread {thread} outside its key"
				)
			},
			| Self::Unparsable { key } => write!(f, "key cannot be read: {}", key.escape_ascii()),
		}
	}
}

/// Reads a key's room and user, and where the row records its thread.
///
/// The key is split here rather than decoded by its tuple type, because a decoder
/// asserts the layout in debug builds and a damaged key is what this walk is for.
/// A kind the receipt reader could not decode makes the whole key unreadable, and
/// only a row without a kind has its receipt read.
fn parse<'a>(key: &'a [u8], value: &[u8]) -> Option<Row<'a>> {
	let (room_id, rest) = split(key)?;
	let (_count, rest) = rest.split_first_chunk::<COUNT>()?;
	let rest = rest.strip_prefix(&[SEP])?;
	let (user_id, kind) =
		split(rest).map_or((rest, None), |(user_id, kind)| (user_id, Some(kind)));

	let room_id = from_utf8(room_id).ok()?.try_into().ok()?;
	let user_id = from_utf8(user_id).ok()?.try_into().ok()?;
	let thread = match kind {
		| Some(_) => Thread::Keyed,
		| None => receipt_thread(value).map_or(Thread::Unthreaded, Thread::Unkeyed),
	};

	kind.is_none_or(readable)
		.then_some((room_id, user_id, thread))
}

fn split(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
	let at = bytes.iter().position(|&byte| byte == SEP)?;
	let (head, tail) = bytes.split_at(at);

	Some((head, tail.strip_prefix(&[SEP])?))
}

/// Reads the thread the writer keys this row's receipt by.
///
/// The first receipt decides, as the writer takes it. A value that does not
/// decode, an unthreaded receipt and an empty thread all answer none, leaving the
/// row the unthreaded legacy row the writer's sweep and the reader already take
/// it for.
fn receipt_thread(value: &[u8]) -> Option<Id> {
	let Stored { content } = leading_json(value).ok()?;

	content
		.values()
		.next()
		.and_then(|receipts| receipts.values().next())
		.and_then(|users| users.values().next())
		.and_then(|receipt| receipt.thread.as_str())
		.filter(|thread| !thread.is_empty())
		.map(Into::into)
}

/// Whether a thread kind decodes as the receipt reader takes it.
///
/// The reader takes the kind as text, and tolerates one separator after it.
fn readable(kind: &[u8]) -> bool { from_utf8(kind.strip_suffix(&[SEP]).unwrap_or(kind)).is_ok() }

/// The room and user of an unthreaded row whose key has no kind.
///
/// Only such a row can repeat or be repeated, since no writer that ends its keys
/// at the user ever deleted a thread's row.
fn unthreaded<'a>((.., row): &StoredRow<'a>) -> Option<HolderRef<'a>> {
	row.as_ref()
		.filter(|(.., thread)| matches!(thread, Thread::Unthreaded))
		.map(|&(room_id, user_id, _)| (room_id, user_id))
}

/// Moves the walk on to a row, reporting whether it repeats the last row's holder.
///
/// A row with no holder, readable or not, clears the one kept, which is how it
/// breaks adjacency; a repeat keeps it.
fn advance(last: &mut Option<Holder>, row: Option<HolderRef<'_>>) -> bool {
	let repeated = last.as_ref().zip(row).is_some_and(holds);

	if !repeated {
		*last = row.map(holder);
	}

	repeated
}

fn holds(((room, user), (room_id, user_id)): (&Holder, HolderRef<'_>)) -> bool {
	room.as_str() == room_id.as_str() && user.as_str() == user_id.as_str()
}

fn holder((room_id, user_id): HolderRef<'_>) -> Holder {
	(room_id.as_str().into(), user_id.as_str().into())
}

fn finding((key, value, row): StoredRow<'_>, repeated: bool) -> Option<Finding> {
	match row {
		| None => Some(Finding::Unparsable { key: KeyBuf::from_slice(key) }),
		| Some((room_id, user_id, Thread::Unthreaded)) if repeated => Some(Finding::Repeated {
			key: KeyBuf::from_slice(key),
			room_id: room_id.as_str().into(),
			user_id: user_id.as_str().into(),
		}),
		| Some((room_id, user_id, Thread::Unkeyed(thread))) => Some(Finding::Unkeyed {
			key: KeyBuf::from_slice(key),
			value: value.into(),
			room_id: room_id.as_str().into(),
			user_id: user_id.as_str().into(),
			thread,
		}),
		| Some(_) => None,
	}
}
