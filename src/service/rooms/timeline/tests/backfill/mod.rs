use ruma::event_id;
use tuwunel_core::{Result, config::Figment, utils::time::now_millis};
use tuwunel_matrix::{
	event::Sticky,
	pdu::{PduCount, PduEvent, PduId, RawPduId},
};

use super::{assert_words_beside_row, batched, key, staged};
use crate::test_utils::{fixture, pdu_id};

#[tokio::test]
async fn stages_words_in_the_prepend() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = pdu_id(10);
	let (pdu, json) = batched(event_id!("$backfilled:localhost"))?;
	let txn = services.timeline.backfill_txn(&id, &pdu, &json);

	assert_words_beside_row(&staged(&txn), &id);

	Ok(())
}

#[tokio::test]
async fn stages_the_sticky_entry_in_the_prepend() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let id = PduId {
		shortroomid: 1,
		count: PduCount::Backfilled(-10),
	};

	let id: RawPduId = id.into();
	let (pdu, json) = batched(event_id!("$backfilled:localhost"))?;
	let now = now_millis().try_into()?;
	let sticky = PduEvent {
		sticky: Some(Sticky { duration_ms: 60_000 }),
		origin_server_ts: now,
		..pdu.clone()
	};

	let position = id.as_bytes();
	let entry = key("pduid_stickyuntil", position);
	let keys = |pdu| staged(&services.timeline.backfill_txn(&id, pdu, &json));
	let written = keys(&sticky);

	assert!(written.contains(&key("pduid_pdu", position)), "the event's row");
	assert!(written.contains(&entry), "and its sticky entry share one write");
	assert!(!keys(&pdu).contains(&entry), "a plain event gained a sticky entry");

	Ok(())
}
