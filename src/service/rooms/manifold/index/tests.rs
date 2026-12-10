use std::iter::repeat_n;

use minicbor::{CborLen, to_vec};
use tuwunel_core::{Err, Result};

use super::{Cells, Changed, MAX_BYTES, MAX_CELLS};

/// Holds up to three steps of a sparse value's walk, an error as `None`.
type Steps<'a> = Vec<Option<(&'a str, &'a str)>>;

/// Names a member's cell, the kind of cell most versions change.
const MEMBER: (&str, &str) = ("m.room.member", "@a:x");

/// Names the smallest cell with a type, whose entry takes three bytes.
///
/// With the tag, `MAX_CELLS` of them and one more take `4 + 3 * MAX_CELLS`
/// bytes; while that fits in `MAX_BYTES`, such rows meet only the count cap.
const TINY: (&str, &str) = ("t", "");

/// Each of these sparse values starts with an entry that does not parse.
///
/// A cut name, a cut head and a missing state key; an integer, a byte string,
/// two byte strings and indefinite-length text where a type belongs, and a byte
/// string where a state key belongs; then a type and a state key that are not
/// UTF-8.
const MALFORMED: [&[u8]; 10] = [
	&[0x00, 0x61],
	&[0x00, 0x78],
	&[0x00, 0x61, b'a'],
	&[0x00, 0x05, 0x60],
	&[0x00, 0x41, b'a', 0x60],
	&[0x00, 0x41, b'a', 0x40],
	&[0x00, 0x7F, 0x61, b'a', 0xFF, 0x60],
	&[0x00, 0x61, b'a', 0x41, b'b'],
	&[0x00, 0x61, 0xFF, 0x60],
	&[0x00, 0x60, 0x61, 0xFF],
];

#[test]
fn dense_is_empty_and_sparse_leads_with_zero() -> Result {
	let none: [(&str, &str); 0] = [];

	assert!(matches!(Changed::decode(&[])?, Changed::Dense), "an empty value is dense");
	assert!(cells(&[0x00])?.is_empty(), "the tag alone is a sparse row of no cell");
	assert_eq!(Changed::encode(none).as_slice(), [0x00], "no cell encodes the tag alone");

	for tag in 0x01..=u8::MAX {
		let entry = [tag, 0x61, b'a', 0x60];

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
		b"\x00\x6Dm.room.member\x64@a:x",
		"the tag, then each name as a text item whose head carries its length",
	);

	assert_eq!(cells(&value)?, [MEMBER], "the row decodes to its one cell");

	Ok(())
}

#[test]
fn entries_round_trip_in_the_given_order() -> Result {
	let long_type = "t".repeat(300);
	let [last_one, first_two, last_two, first_three] =
		[23, 24, 255, 256].map(|len| "n".repeat(len));

	let given = [
		("\u{10ffff}", "\u{0}"),
		(MEMBER.0, "\u{7f}"),
		("\u{80}", ""),
		(long_type.as_str(), "\u{ffff}"),
		(long_type.as_str(), "\u{ffff}"),
		("\u{0}", "\u{10ffff}"),
	];

	let edges = [
		(last_one.as_str(), first_two.as_str()),
		(last_two.as_str(), first_three.as_str()),
	];

	let value = Changed::encode(given);
	let sized = Changed::encode(edges);

	assert_eq!(cells(&value)?, given, "the cells come back as given, the repeat kept");
	assert_eq!(cells(&sized)?, edges, "names at each edge of a head's width come back");
	assert_eq!(
		sized.len(),
		1 + (1 + 23) + (2 + 24) + (2 + 255) + (3 + 256),
		"each name takes the shortest head for its length",
	);

	Ok(())
}

#[test]
fn caps_turn_a_row_dense() -> Result {
	let (padding, filling) = state_keys_filling(MAX_BYTES);
	let overpadding = format!("{padding}k");
	let huge = "k".repeat(MAX_BYTES + 65_536);
	let full = [("t", padding.as_str()), ("t", filling.as_str())];
	let over = [("t", overpadding.as_str()), ("t", filling.as_str())];
	let reversed = [("t", filling.as_str()), ("t", padding.as_str())];
	let over_reversed = [("t", filling.as_str()), ("t", overpadding.as_str())];
	let at_cap = Changed::encode(repeat_n(TINY, MAX_CELLS));
	let past_cap = repeat_n(TINY, MAX_CELLS + 1);
	let value = Changed::encode(full);
	let reversed_value = Changed::encode(reversed);

	assert_eq!(cells(&at_cap)?.len(), MAX_CELLS, "as many cells as the cap is sparse");
	assert!(Changed::encode(past_cap.clone()).is_empty(), "one cell more is dense");
	assert!(
		Changed::encode(past_cap.filter(|_| true)).is_empty(),
		"one cell more is dense when the cells do not say how many they are",
	);

	assert_eq!(value.len(), MAX_BYTES, "two cells fill the byte cap, the tag and heads counted");
	assert_eq!(cells(&value)?, full, "a row as long as the cap is sparse");
	assert!(Changed::encode(over).is_empty(), "one byte more is dense");
	assert_eq!(
		cells(&reversed_value)?,
		reversed,
		"the cells in the other order fill the cap too"
	);
	assert!(
		Changed::encode(over_reversed).is_empty(),
		"one byte more in the other order is dense"
	);
	assert!(
		Changed::encode([(huge.as_str(), "")]).is_empty(),
		"a type longer than the byte cap and u16::MAX is dense",
	);

	assert!(
		Changed::encode([("t", huge.as_str())]).is_empty(),
		"a state key longer than the byte cap and u16::MAX is dense",
	);

	Ok(())
}

#[test]
fn readers_accept_rows_over_the_caps() -> Result {
	let state_key = "k".repeat(MAX_BYTES.div_ceil(MAX_CELLS));
	let entry = concat(&[&text_item("t"), &text_item(&state_key)]);
	let value = concat(&[&[0x00], &entry.repeat(MAX_CELLS + 5)]);
	let expected = repeat_n(("t", state_key.as_str()), MAX_CELLS + 5);

	assert!(value.len() > MAX_BYTES, "the row is longer than the byte cap");
	assert!(cells(&value)?.into_iter().eq(expected), "every cell is read");
	assert_eq!(
		cells(&[0x00, 0x78, 0x01, b'a', 0x79, 0x00, 0x01, b'b'])?,
		[("a", "b")],
		"names behind heads wider than they need are read",
	);

	Ok(())
}

#[test]
fn malformed_entries_end_the_row() -> Result {
	for value in MALFORMED {
		assert_eq!(walked(value)?, [None], "{value:x?} yields its error, then ends");
	}

	assert_eq!(
		walked(&[0x00, 0x61, b'a', 0x60, 0x61])?,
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

/// The state keys of two cells of type `"t"` whose row takes `len` bytes: a
/// short one, then one filling the rest.
///
/// The tag, both types and the short key's head and first byte take seven
/// bytes; the short key takes up what a narrower head on the long one leaves.
fn state_keys_filling(len: usize) -> (String, String) {
	let rest = len.saturating_sub(7);
	let long = "k".repeat(rest.saturating_sub(rest.cbor_len(&mut ())));
	let slack = rest.saturating_sub(long.as_str().cbor_len(&mut ()));

	("k".repeat(slack.saturating_add(1)), long)
}

fn concat(parts: &[&[u8]]) -> Vec<u8> { parts.concat() }

fn text_item(name: &str) -> Vec<u8> { to_vec(name).unwrap() }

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
