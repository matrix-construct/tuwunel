//! Expected-row probes tell one write from two.

use std::sync::Arc;

use ruma::{RoomId, room_id};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{Txn, keyval::KeyBuf};

use super::Observations;
use crate::{
	Services,
	test_utils::{ExpectedRow, expected_at_write, fixture},
};

const POINTERS: &str = "roomid_shortstatehash";
const EVENT_ROWS: &str = "shorteventid_shortstatehash";
const POINTER: [u8; 8] = 7_u64.to_be_bytes();

/// An event row with an after-state is seventeen bytes long.
const EVENT_ROW: [u8; 17] = [0x11; 17];

/// This value differs from `EVENT_ROW` in every byte, at the same length.
const OTHER_ROW: [u8; 17] = [0x22; 17];

/// A write that leaves every expected row in one batch passes every probe; one
/// leaving a row with another value fails them all.
#[tokio::test]
async fn expected_rows_pass_one_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rows = case(services, room_id!("!w:x"), 1, 2, &EVENT_ROW);
	let seen = observe(services, &rows, &[&rows]).await?;

	assert_eq!(seen, [Some(true); 3], "every row lands in the one write");

	let rows = case(services, room_id!("!v:x"), 3, 4, &EVENT_ROW);
	let other = case(services, room_id!("!v:x"), 3, 4, &OTHER_ROW);
	let seen = observe(services, &rows, &[&other]).await?;

	assert_eq!(seen, [Some(false); 3], "an event row written with another value");

	Ok(())
}

/// Rows split across two writes fail a probe whichever half commits first, a
/// deletion committed alone, first or last, included.
#[tokio::test]
async fn expected_rows_fail_two_writes_in_either_order() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rows = case(services, room_id!("!a:x"), 10, 11, &EVENT_ROW);
	let seen = observe(services, &rows, &[&rows[..1], &rows[1..]]).await?;

	assert!(seen.contains(&Some(false)), "the pointer written first: {seen:?}");

	let rows = case(services, room_id!("!b:x"), 12, 13, &EVENT_ROW);
	let seen = observe(services, &rows, &[&rows[1..], &rows[..1]]).await?;

	assert!(seen.contains(&Some(false)), "the pointer written last: {seen:?}");

	let rows = case(services, room_id!("!c:x"), 14, 15, &EVENT_ROW);
	let seen = observe(services, &rows, &[&rows[2..], &rows[..2]]).await?;

	assert!(seen.contains(&Some(false)), "the deletion written first: {seen:?}");

	let rows = case(services, room_id!("!d:x"), 16, 17, &EVENT_ROW);
	let seen = observe(services, &rows, &[&rows[..2], &rows[2..]]).await?;

	assert!(seen.contains(&Some(false)), "the deletion written last: {seen:?}");

	Ok(())
}

/// An expected row the write never touches observes nothing, and fails the
/// probes that read it.
#[tokio::test]
async fn untouched_row_never_notifies() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let rows = [pointer(room_id!("!u:x")), (EVENT_ROWS, event_key(20), Some(EVENT_ROW.to_vec()))];

	let seen = observe(services, &rows, &[&rows[..1]]).await?;

	assert_eq!(seen, [Some(false), None], "the untouched row never notified");

	Ok(())
}

/// Seeds the event row a case deletes, and returns the rows its write must
/// leave: the room's pointer, an event row, and the seeded row deleted.
fn case(
	services: &Services,
	room_id: &RoomId,
	written: u64,
	deleted: u64,
	event_row: &[u8],
) -> [ExpectedRow; 3] {
	let seeded = (EVENT_ROWS, event_key(deleted), Some(POINTER.to_vec()));

	commit(services, &[seeded]);

	[
		pointer(room_id),
		(EVENT_ROWS, event_key(written), Some(event_row.to_vec())),
		(EVENT_ROWS, event_key(deleted), None),
	]
}

/// Commits each run of rows in a write of its own, in order, while probes
/// watch the expected rows, and returns what they saw.
async fn observe(
	services: &Arc<Services>,
	expected: &[ExpectedRow],
	runs: &[&[ExpectedRow]],
) -> Result<Observations> {
	let writes = async {
		for rows in runs {
			commit(services, rows);
		}

		Ok(())
	};

	expected_at_write(services, expected, writes).await
}

/// Commits rows in one write: a row with a value is put, one without deleted.
fn commit(services: &Services, rows: &[ExpectedRow]) {
	rows.iter()
		.fold(services.db.txn(), |txn, row| staged(services, txn, row))
		.execute();
}

fn staged(services: &Services, mut txn: Txn, (map, key, value): &ExpectedRow) -> Txn {
	match value {
		| Some(value) => txn.insert_raw(&services.db[*map], key, value),
		| None => txn.del_raw(&services.db[*map], key),
	}

	txn
}

fn pointer(room_id: &RoomId) -> ExpectedRow {
	(POINTERS, KeyBuf::from_slice(room_id.as_bytes()), Some(POINTER.to_vec()))
}

fn event_key(shorteventid: u64) -> KeyBuf { KeyBuf::from_slice(&shorteventid.to_be_bytes()) }
