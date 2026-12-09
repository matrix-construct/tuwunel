use std::iter::repeat_n;

use tuwunel_core::{Err, Result};

use super::{Cells, Changed, MAX_BYTES, MAX_CELLS};

/// Holds up to three steps of a sparse value's walk, an error as `None`.
type Steps<'a> = Vec<Option<(&'a str, &'a str)>>;

/// Names a member's cell, the kind of cell most versions change.
const MEMBER: (&str, &str) = ("m.room.member", "@a:x");

/// Names the smallest cell with a type, whose entry takes five bytes.
///
/// A row of `MAX_CELLS` of them stays under `MAX_BYTES` unless the byte cap is
/// under five bytes a cell, so such a row meets only the count cap.
const TINY: (&str, &str) = ("t", "");

/// Each of these sparse values starts with an entry that does not parse.
///
/// A cut length, a cut name, a missing state key length, then a type and a
/// state key that are not UTF-8.
const MALFORMED: [&[u8]; 5] = [
	&[0x00, 0x00],
	&[0x00, 0x00, 0x05, b'a', b'b'],
	&[0x00, 0x00, 0x01, b'a'],
	&[0x00, 0x00, 0x01, 0xFF, 0x00, 0x00],
	&[0x00, 0x00, 0x01, b'a', 0x00, 0x01, 0xC0],
];

#[test]
fn dense_is_empty_and_sparse_leads_with_zero() -> Result {
	let none: [(&str, &str); 0] = [];

	assert!(matches!(Changed::decode(&[])?, Changed::Dense), "an empty value is dense");
	assert!(cells(&[0x00])?.is_empty(), "the tag alone is a sparse row of no cell");
	assert_eq!(Changed::encode(none).as_slice(), [0x00], "no cell encodes the tag alone");

	for tag in 0x01..=u8::MAX {
		let entry = [tag, 0x00, 0x01, b'a', 0x00, 0x00];

		assert!(refused(&[tag]), "{tag:#04x} alone is refused");
		assert!(refused(&entry), "{tag:#04x} before an entry is refused");
	}

	Ok(())
}

#[test]
fn sparse_row_bytes() -> Result {
	let value = Changed::encode([MEMBER]);

	assert_eq!(
		value.as_slice(),
		b"\x00\x00\x0Dm.room.member\x00\x04@a:x",
		"the tag, then each name after its big-endian length",
	);

	assert_eq!(cells(&value)?, [MEMBER], "the row decodes to its one cell");

	Ok(())
}

#[test]
fn entries_round_trip_in_the_given_order() -> Result {
	let long_type = "t".repeat(300);
	let given = [
		("\u{10ffff}", "\u{0}"),
		(MEMBER.0, "\u{7f}"),
		("\u{80}", ""),
		(long_type.as_str(), "\u{ffff}"),
		(long_type.as_str(), "\u{ffff}"),
		("\u{0}", "\u{10ffff}"),
	];

	let value = Changed::encode(given);

	assert_eq!(cells(&value)?, given, "the cells come back as given, the repeat kept");

	Ok(())
}

#[test]
fn caps_turn_a_row_dense() -> Result {
	let filling = "k".repeat(MAX_BYTES - 12);
	let overfilling = "k".repeat(MAX_BYTES - 11);
	let huge = "k".repeat(70_000);
	let full = [("t", "k"), ("t", filling.as_str())];
	let over = [("t", "k"), ("t", overfilling.as_str())];
	let at_cap = Changed::encode(repeat_n(TINY, MAX_CELLS));
	let past_cap = repeat_n(TINY, MAX_CELLS + 1);
	let value = Changed::encode(full);

	assert_eq!(cells(&at_cap)?.len(), MAX_CELLS, "as many cells as the cap is sparse");
	assert!(Changed::encode(past_cap.clone()).is_empty(), "one cell more is dense");
	assert!(
		Changed::encode(past_cap.filter(|_| true)).is_empty(),
		"one cell more is dense when the cells do not say how many they are",
	);

	assert_eq!(value.len(), MAX_BYTES, "two cells fill the byte cap, the tag counted");
	assert_eq!(cells(&value)?, full, "a row as long as the cap is sparse");
	assert!(Changed::encode(over).is_empty(), "one byte more is dense");
	assert!(Changed::encode([(huge.as_str(), "")]).is_empty(), "a long type is dense");
	assert!(Changed::encode([("t", huge.as_str())]).is_empty(), "a long state key is dense");

	Ok(())
}

#[test]
fn readers_accept_rows_over_the_caps() -> Result {
	let state_key = "k".repeat(MAX_BYTES.div_ceil(MAX_CELLS));
	let state_key_len = u16::try_from(state_key.len())?.to_be_bytes();
	let entry = concat(&[&[0x00, 0x01], b"t", &state_key_len, state_key.as_bytes()]);
	let value = concat(&[&[0x00], &entry.repeat(MAX_CELLS + 5)]);
	let expected = repeat_n(("t", state_key.as_str()), MAX_CELLS + 5);

	assert!(value.len() > MAX_BYTES, "the row is longer than the byte cap");
	assert!(cells(&value)?.into_iter().eq(expected), "every cell is read");

	Ok(())
}

#[test]
fn malformed_entries_end_the_row() -> Result {
	for value in MALFORMED {
		assert_eq!(walked(value)?, [None], "{value:x?} yields its error, then ends");
	}

	assert_eq!(
		walked(&[0x00, 0x00, 0x01, b'a', 0x00, 0x00, 0x00])?,
		[Some(("a", "")), None],
		"a good entry, then a cut one's error, then the end",
	);

	Ok(())
}

fn cells(value: &[u8]) -> Result<Vec<(&str, &str)>> { sparse(value)?.collect() }

fn sparse(value: &[u8]) -> Result<Cells<'_>> {
	match Changed::decode(value)? {
		| Changed::Sparse(cells) => Ok(cells),
		| Changed::Dense => Err!("{value:x?} is dense"),
	}
}

fn refused(value: &[u8]) -> bool {
	Changed::decode(value).is_err_and(|error| !error.is_not_found())
}

fn concat(parts: &[&[u8]]) -> Vec<u8> { parts.concat() }

/// Collects up to three steps of a sparse value's walk, an error as `None`.
///
/// The third step catches a walk that goes on after a cell and an error.
fn walked(value: &[u8]) -> Result<Steps<'_>> {
	sparse(value).map(|cells| cells.take(3).map(cell).collect())
}

/// Takes a step's cell, or `None` for its error.
///
/// The error must not read as not found: a malformed row is no missing one.
fn cell<'a>(step: Result<(&'a str, &'a str)>) -> Option<(&'a str, &'a str)> {
	step.inspect_err(|error| assert!(!error.is_not_found(), "{error} reads as not found"))
		.ok()
}
