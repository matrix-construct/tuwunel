//! The index row's value: the cells a chain version changed.
//!
//! A delta between two versions reads only the cells the index rows between
//! them name. An empty value is dense: the version may have changed any cell.
//! A sparse value is the `0x00` tag then its entries, each the event type and
//! then the state key, every name led by its length as a big-endian `u16`; it
//! may hold none. A reader takes any count, length and order of entries, so the
//! caps bind only the writer and change without a migration.

#[cfg(test)]
mod tests;

use std::mem::take;

use tuwunel_core::{
	Err, Result, err, implement,
	smallvec::SmallVec,
	utils::{BoolExt, str_from_bytes},
};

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

/// Longest sparse value in bytes the writer emits, its tag included; longer
/// encodes dense.
///
/// A starting value, to be set from measurements of real stores.
pub(crate) const MAX_BYTES: usize = 8_192;

const SPARSE: u8 = 0x00;
const LENGTHS: usize = 2 * size_of::<u16>();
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
/// `MAX_BYTES`, or when a name is longer than `u16::MAX` bytes; no cells encode
/// the sparse tag alone. Each type is read as the walk reaches it, so nothing
/// past a cap is collected, and cells whose size hint already passes
/// `MAX_CELLS` are not walked at all.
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
		.try_fold(sparse, |mut value, (count, (kind, state_key))| {
			value.extend(entry(count, value.len(), kind.as_ref(), state_key)?);
			Some(value)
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

/// The bytes of the entry `count` cells in, for a value `len` bytes long so
/// far, or `None` when it would take the value past a cap.
///
/// A name too long for its length encodes dense rather than panicking.
fn entry<'a>(
	count: usize,
	len: usize,
	kind: &'a str,
	state_key: &'a str,
) -> Option<impl Iterator<Item = u8> + 'a> {
	let kind_len = u16::try_from(kind.len()).ok()?;
	let state_key_len = u16::try_from(state_key.len()).ok()?;
	let len = len
		.saturating_add(LENGTHS)
		.saturating_add(kind.len())
		.saturating_add(state_key.len());

	let fits = count < MAX_CELLS && len <= MAX_BYTES;

	fits.then(|| {
		kind_len
			.to_be_bytes()
			.into_iter()
			.chain(kind.bytes())
			.chain(state_key_len.to_be_bytes())
			.chain(state_key.bytes())
	})
}

fn split_name(bytes: &[u8]) -> Result<(&str, &[u8])> {
	let (len, rest) = bytes
		.split_first_chunk()
		.ok_or_else(|| err!(Database("An index entry is cut inside a length.")))?;

	let (name, rest) = rest
		.split_at_checked(usize::from(u16::from_be_bytes(*len)))
		.ok_or_else(|| err!(Database("An index entry is cut inside a name.")))?;

	Ok((str_from_bytes(name)?, rest))
}
