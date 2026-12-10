//! An event's row: the room's state before the event and, once recorded, the
//! state after it.
//!
//! The value is the before-state's hash, 8 bytes big-endian; when the
//! after-state is recorded, a `0xFF` separator and its hash follow, 17 bytes in
//! all. A hash may hold `0xFF` bytes, so both are read by offset. The tuple
//! codec would write a separator after a missing optional, 9 bytes, so the row
//! is encoded here and a row without an after-state stays the bare 8 bytes.

#[cfg(test)]
mod tests;

use std::iter::once;

use tuwunel_core::{Err, Result, arrayvec::ArrayVec, err, implement, utils::u64_from_bytes};
use tuwunel_database::SEP;

use crate::rooms::short::ShortStateHash;

/// An event's row as written.
///
/// Its 17 bytes fit the longer form, the before-state, the separator and the
/// after-state; a row without an after-state fills the first 8.
pub type Value = ArrayVec<u8, 17>;

/// The room's states an event's row records.
///
/// Every row records the state before its event; the state after it is
/// recorded only where a writer has it, and a row without one reads as `None`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct State {
	/// The room's state before the event.
	pub before: ShortStateHash,

	/// The room's state after the event, when recorded.
	pub after: Option<ShortStateHash>,
}

/// Reads an event's row.
///
/// The before-state fills the first 8 bytes. Whatever follows must be the
/// separator and exactly one more hash, so a row of any other width is refused
/// rather than read for its first 8 bytes.
///
/// # Errors
///
/// A row shorter than 8 bytes, one with any byte but `0xFF` at offset 8, or one
/// whose after-state is not exactly 8 bytes.
#[implement(State)]
pub fn decode(value: &[u8]) -> Result<Self> {
	let (before, rest) = value
		.split_first_chunk()
		.ok_or_else(|| err!(Database("An event row of {} bytes is too short.", value.len())))?;

	let after = match rest {
		| [] => Ok(None),
		| [SEP, after @ ..] => u64_from_bytes(after).map(Some),
		| [byte, ..] =>
			Err!(Database("An event row holds {byte:#04x} where its separator belongs.")),
	}?;

	let before = u64::from_be_bytes(*before);

	Ok(Self { before, after })
}

/// Encodes an event's row: the before-state, then the separator and the
/// after-state when it is recorded.
///
/// A row without an after-state is the bare 8 bytes every release has written.
#[implement(State)]
#[must_use]
pub fn encode(self) -> Value {
	let after = self
		.after
		.into_iter()
		.flat_map(|after| once(SEP).chain(after.to_be_bytes()));

	self.before
		.to_be_bytes()
		.into_iter()
		.chain(after)
		.collect()
}
