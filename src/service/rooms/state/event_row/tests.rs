use tuwunel_core::{Result, config::Figment};

use super::State;
use crate::test_utils::fixture;

/// A before-state with `0xFF` bytes in it.
///
/// A decoder splitting at the separator would cut a row short at such a byte,
/// so a round trip shows the before-state is read by offset.
const BEFORE: u64 = 0xFF00_FF00_FF00_FF00;

/// An after-state whose first byte is `0xFF`, as `BEFORE`'s is.
///
/// An optional read after the separator takes a leading `0xFF` as `None`, so a
/// round trip shows the after-state is read by offset too. Its other bytes
/// differ from `BEFORE`'s in value and in order, so a swap of the two states, a
/// little-endian read, or both, shows.
const AFTER: u64 = 0xFF01_FE02_FD03_FC04;

#[test]
fn an_absent_after_state_is_eight_bytes() -> Result {
	let state = State { before: BEFORE, after: None };
	let row = state.encode();

	assert_eq!(row.as_slice(), BEFORE.to_be_bytes(), "the before-state alone, no separator");
	assert_eq!(State::decode(&row)?, state, "the bare row decodes equal");

	Ok(())
}

#[test]
fn an_after_state_is_seventeen_bytes() -> Result {
	let state = State { before: BEFORE, after: Some(AFTER) };
	let row = state.encode();

	assert_eq!(row.as_slice(), long_row(0xFF), "both states around the separator");
	assert_eq!(State::decode(&row)?, state, "the long row decodes equal");

	Ok(())
}

#[test]
fn malformed_rows_are_refused() {
	let before = BEFORE.to_be_bytes();
	let after = AFTER.to_be_bytes();

	let rows = [
		("an empty row", Vec::new()),
		("a 1-byte row", concat(&[&before[..1]])),
		("a 7-byte row", concat(&[&before[..7]])),
		("a separator with no after-state", concat(&[&before, &[0xFF]])),
		("a 9-byte row with no separator", concat(&[&before, &[0x00]])),
		("an after-state cut short", concat(&[&before, &[0xFF], &after[..7]])),
		("an after-state with a byte over", concat(&[&before, &[0xFF], &after, &[0x00]])),
		("a 17-byte row with the wrong separator", long_row(0x00)),
	];

	for (what, row) in rows {
		assert!(is_non_missing_error(State::decode(&row)), "{what} is refused");
	}
}

#[tokio::test]
async fn rows_of_each_width_read_back() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rows = &services.db["shorteventid_shortstatehash"];
	let state = &services.state;

	rows.insert(&1_u64.to_be_bytes(), long_row(0xFF));
	rows.insert(&2_u64.to_be_bytes(), BEFORE.to_be_bytes());
	rows.insert(&4_u64.to_be_bytes(), concat(&[&BEFORE.to_be_bytes(), &[0xFF]]));
	rows.insert(&5_u64.to_be_bytes(), long_row(0x00));

	let both = State { before: BEFORE, after: Some(AFTER) };
	let bare = State { before: BEFORE, after: None };

	assert_eq!(state.get_shortstatehash(1).await?, BEFORE, "a long row reads its before-state");
	assert_eq!(state.get_event_state(1).await?, both, "a long row reads both states");
	assert_eq!(state.get_shortstatehash(2).await?, BEFORE, "a bare row is its before-state");
	assert_eq!(state.get_event_state(2).await?, bare, "a bare row has no after-state");

	assert!(
		state
			.get_shortstatehash(3)
			.await
			.is_err_and(|error| error.is_not_found()),
		"a missing row is not found for its head",
	);

	assert!(
		state
			.get_event_state(3)
			.await
			.is_err_and(|error| error.is_not_found()),
		"a missing row is not found for its states",
	);

	for id in [4, 5] {
		assert!(
			is_non_missing_error(state.get_shortstatehash(id).await),
			"row {id}'s head is refused"
		);
		assert!(
			is_non_missing_error(state.get_event_state(id).await),
			"row {id}'s states are refused"
		);
	}

	Ok(())
}

/// Builds a 17-byte row of `BEFORE` and `AFTER` around the given separator.
///
/// With `0xFF` it is the long row as written; with any other byte, a damaged
/// one.
fn long_row(separator: u8) -> Vec<u8> {
	concat(&[&BEFORE.to_be_bytes(), &[separator], &AFTER.to_be_bytes()])
}

fn concat(parts: &[&[u8]]) -> Vec<u8> { parts.concat() }

fn is_non_missing_error<T>(result: Result<T>) -> bool {
	result.is_err_and(|error| !error.is_not_found())
}
