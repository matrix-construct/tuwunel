use futures::StreamExt;
use ruma::{EventId, event_id, room_id, user_id};
use serde_json::{from_value, json, to_vec};
use tuwunel_core::{Result, at, config::Figment, utils::time::now_millis};
use tuwunel_matrix::pdu::{PduCount, PduEvent, PduId, RawPduId};

use crate::{
	Services,
	test_utils::{fixture, pdu_json, with_field},
};

const SHORTROOMID: u64 = 1;

/// Older history is offered by the count it was stored under.
///
/// It comes ahead of what was appended, as its positions do, and a reader past
/// that count is not offered it again.
#[tokio::test]
async fn older_history_is_offered_by_when_it_was_stored() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let neighbour = SHORTROOMID.saturating_add(1);

	store(services, SHORTROOMID, PduCount::Backfilled(-3), event_id!("$older:localhost"))?;
	store(services, SHORTROOMID, PduCount::Normal(4), event_id!("$appended:localhost"))?;
	store(services, SHORTROOMID, PduCount::Backfilled(-5), event_id!("$oldest:localhost"))?;
	store(services, neighbour, PduCount::Backfilled(-4), event_id!("$neighbour:localhost"))?;
	services.sticky.read_backfilled().await;

	let older = PduCount::Backfilled(-3);
	let appended = PduCount::Normal(4);
	let oldest = PduCount::Backfilled(-5);
	let cases: [(u64, u64, &[PduCount]); 7] = [
		(0, 5, &[oldest, older, appended]),
		(0, 3, &[older]),
		(2, 4, &[older, appended]),
		(3, 5, &[oldest, appended]),
		(4, 5, &[oldest]),
		(5, 9, &[]),
		(0, PduCount::max().into_unsigned(), &[oldest, older, appended]),
	];

	for (since, through, expected) in cases {
		let offered: Vec<_> = services
			.sticky
			.unexpired(SHORTROOMID, since, through, now_millis())
			.map(at!(0))
			.collect()
			.await;

		assert_eq!(offered, expected, "after {since}, through {through}");
	}

	Ok(())
}

/// Only a row stored after the reader's position opens the scan.
///
/// Until startup reads the index, every reader scans. Afterward, newer rows from
/// either process count.
#[tokio::test]
async fn only_a_newer_row_opens_the_scan() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let sticky = &services.sticky;
	let stored_before = position(SHORTROOMID, PduCount::Backfilled(-7));
	let until = now_millis().saturating_add(60_000);

	services.db["pduid_stickyuntil"].insert(&stored_before, until.to_be_bytes());

	assert!(sticky.backfilled_after(100), "an unread index was passed over");

	// Stored while the index is still unread, and the read must not lose it.
	store(services, SHORTROOMID, PduCount::Backfilled(-6), event_id!("$early:localhost"))?;
	sticky.read_backfilled().await;

	assert!(sticky.backfilled_after(6), "a row from an earlier process was passed over");
	assert!(!sticky.backfilled_after(7), "a reader past every row still scans");

	store(services, SHORTROOMID, PduCount::Normal(8), event_id!("$appended:localhost"))?;

	assert!(!sticky.backfilled_after(7), "an appended event opened the scan");

	store(services, SHORTROOMID, PduCount::Backfilled(-9), event_id!("$late:localhost"))?;

	assert!(sticky.backfilled_after(8), "a row stored since was passed over");
	assert!(!sticky.backfilled_after(9), "a reader past every row still scans");

	Ok(())
}

fn store(services: &Services, shortroomid: u64, count: PduCount, event_id: &EventId) -> Result {
	let event = pdu_json(
		event_id,
		room_id!("!sticky:localhost"),
		user_id!("@sender:localhost"),
		"m.room.message",
		&json!({ "msgtype": "m.text", "body": "sticky" }),
	);

	let event = with_field(event, "origin_server_ts", json!(now_millis()));
	let event = with_field(event, "sticky", json!({ "duration_ms": 600_000 }));
	let pdu: PduEvent = from_value(event.clone())?;
	let pdu_id = position(shortroomid, count);
	let mut txn = services.db.txn();

	txn.insert_raw(&services.db["pduid_pdu"], pdu_id, to_vec(&event)?);
	services.sticky.stage(&mut txn, &pdu_id, &pdu);
	txn.execute();

	Ok(())
}

fn position(shortroomid: u64, count: PduCount) -> RawPduId { PduId { shortroomid, count }.into() }
