//! The index row's value: the cells a chain version changed.
//!
//! A delta between two versions reads only the cells the index rows between
//! them name. An empty value is dense: the version may have changed any cell.
//! A sparse value is the `0x00` tag then its entries, each the event type and
//! then the state key, every name a CBOR text item whose head carries its
//! length; it may hold none. A reader takes any count, length and order of
//! entries, so the caps bind only the writer and change without a migration.

#[cfg(test)]
mod tests;

use std::mem::take;

use minicbor::{CborLen, Decoder, Encoder, decode::Error as DecodeError, encode::write::Writer};
use tuwunel_core::{Err, Result, err, implement, smallvec::SmallVec, utils::BoolExt};

/// An index row's value as written.
///
/// Inline up to a few short entries, as most versions change one cell.
pub type Value = SmallVec<[u8; INLINE_BYTES]>;

/// The cells a chain version changed, as its index row records them.
///
/// A dense row proves only that the version exists.
#[derive(Clone, Debug)]
pub enum Changed<'a> {
	/// The version may have changed any cell.
	Dense,

	/// The version changed these cells, and no other.
	Sparse(Cells<'a>),
}

/// The entries of a sparse value, each an event type and state key borrowed
/// from the value.
///
/// An entry kept past a cursor's next step is copied first, or read from an
/// owned row. An entry that does not parse yields its error and ends the walk.
#[derive(Clone, Debug)]
pub struct Cells<'a> {
	rest: &'a [u8],
}

/// Most entries the writer puts in a sparse value; more encode dense.
///
/// A starting value, to be set from measurements of real stores.
pub(crate) const MAX_CELLS: usize = 256;

/// Longest sparse value in bytes the writer emits, its tag and every name's
/// head included; longer encodes dense.
///
/// A starting value, to be set from measurements of real stores.
pub(crate) const MAX_BYTES: usize = 8_192;

const SPARSE: u8 = 0x00;
const INLINE_BYTES: usize = 64;

/// Reads an index row's value.
///
/// Entries are parsed as the walk reaches them, so a malformed one fails the
/// walk, not this call.
///
/// # Errors
///
/// A value leading with any byte but the sparse tag.
#[implement(Changed, generics = "<'a>", params = "<'a>")]
pub fn decode(value: &'a [u8]) -> Result<Self> {
	match value {
		| [] => Ok(Self::Dense),
		| [SPARSE, rest @ ..] => Ok(Self::Sparse(Cells { rest })),
		| [tag, ..] => Err!(Database("An index row leads with {tag:#04x}, not the sparse tag.")),
	}
}

/// Encodes the cells a chain version changed, in the order given.
///
/// The value is dense once the cells pass `MAX_CELLS` or the value passes
/// `MAX_BYTES`. Zero cells encode as the sparse tag alone. Each type is read as
/// the walk reaches it, so nothing past a cap is collected, and cells whose
/// size hint already passes `MAX_CELLS` are not walked at all.
#[implement(Changed, params = "<'_>")]
#[must_use]
pub fn encode<'c, Kind, Entries>(cells: Entries) -> Value
where
	Kind: AsRef<str>,
	Entries: IntoIterator<Item = (Kind, &'c str)>,
{
	let cells = cells.into_iter();

	if cells.size_hint().0 > MAX_CELLS {
		return Value::new();
	}

	let sparse = Value::from_slice(&[SPARSE]);

	cells
		.enumerate()
		.try_fold(sparse, |value, (count, (kind, state_key))| {
			entry(value, count, kind.as_ref(), state_key)
		})
		.unwrap_or_default()
}

impl<'a> Iterator for Cells<'a> {
	type Item = Result<(&'a str, &'a str)>;

	fn next(&mut self) -> Option<Self::Item> {
		let entries = take(&mut self.rest);

		entries.is_empty().is_false().then(|| {
			let (kind, rest) = split_name(entries)?;
			let (state_key, rest) = split_name(rest)?;

			self.rest = rest;
			Ok((kind, state_key))
		})
	}
}

/// Writes one more entry after the value's `count` cells, or gives `None` when
/// it would take the value past a cap.
fn entry(value: Value, count: usize, kind: &str, state_key: &str) -> Option<Value> {
	let len = value
		.len()
		.saturating_add(kind.cbor_len(&mut ()))
		.saturating_add(state_key.cbor_len(&mut ()));

	let fits = count < MAX_CELLS && len <= MAX_BYTES;

	fits.then(|| appended(value, kind, state_key))
		.flatten()
}

/// Writes the two names as text items.
///
/// Writing to memory never fails; were it to, the row would encode dense.
fn appended(mut value: Value, kind: &str, state_key: &str) -> Option<Value> {
	Encoder::new(Writer::new(&mut value))
		.str(kind)
		.and_then(|encoder| encoder.str(state_key))
		.ok()?;

	Some(value)
}

fn split_name(bytes: &[u8]) -> Result<(&str, &[u8])> {
	let (name, len) = text(bytes)
		.map_err(|error| err!(Database("An index entry does not decode: {error}.")))?;

	bytes
		.split_at_checked(len)
		.map(|(_, rest)| (name, rest))
		.ok_or_else(|| err!(Database("An index entry ends past its row.")))
}

fn text(bytes: &[u8]) -> Result<(&str, usize), DecodeError> {
	let mut decoder = Decoder::new(bytes);

	decoder
		.str()
		.map(|name| (name, decoder.position()))
}
