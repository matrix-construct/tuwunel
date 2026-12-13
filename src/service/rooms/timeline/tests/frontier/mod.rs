//! Checks that a failed read of a room's frontier refuses the event replacing
//! it, with nothing of the event's write committed.
//!
//! One read deletes the room's old leaves as an event replaces them; the other
//! probes a leaf the event does not cite, which a policy-signed send does after
//! taking the room again.

use std::{pin::pin, task::Waker};

use futures::{StreamExt, future::join};
use ruma::{
	OwnedEventId, RoomId,
	events::{
		StateEventType, TimelineEventType,
		room::{message::RoomMessageEventContent, policy::RoomPolicyEventContent},
	},
	room_id,
	serde::Base64,
};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_database::SEP;
use tuwunel_matrix::pdu::PduBuilder;

use super::{PduCount, RoomMutexGuard, at_write::text};
use crate::{
	Services,
	federation::Classification,
	rooms::{short::ShortStateHash, timeline::Message},
	test_utils::{alice, failed_read, fixture, invite_only, leaves, poll_once, send},
	transaction_ids::{RoomScope, RoomTxn},
};

/// Captures a room's frontier, latest event and state, and counts of the
/// database's event rows.
///
/// The leaf rows are the room's stored ones, read or not. The mapping,
/// reference and record counts span every room, so a write to any room
/// changes them.
#[derive(Debug, PartialEq)]
struct Committed {
	leaves: Vec<OwnedEventId>,
	leaf_rows: usize,
	latest: OwnedEventId,
	count: PduCount,
	shortstatehash: ShortStateHash,
	mappings: usize,
	references: usize,
	records: usize,
}

/// A local send whose deletion of the old frontier fails after one leaf is
/// refused with the read's error, and commits nothing.
///
/// The room's frontier holds its create event beside its latest, as a fork
/// leaves it, so the send cites both. The scan's first delete is staged in the
/// event's write, which the error drops.
#[tokio::test]
async fn a_send_over_a_failed_frontier_scan_writes_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!scan:localhost"), alice());
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice, &state_lock).await?;

	let create = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomCreate, "")
		.await?;

	let fork = [room.as_bytes(), &[SEP], create.as_bytes()].concat();

	services.db["roomid_pduleaves"].insert(&fork, create.as_bytes());

	let before = committed(services, room).await?;

	services.state.leaf_scan.fail();

	let error = send(services, room, alice, text("refused"), &state_lock)
		.await
		.expect_err("the send must be refused");

	let after = committed(services, room).await?;

	assert_eq!(error.to_string(), failed_read().to_string(), "the scan's read error");
	assert_eq!(before.leaves.len(), 2, "the send cited two leaves");
	assert_eq!(after, before, "nothing of the send committed");

	Ok(())
}

async fn committed(services: &Services, room: &RoomId) -> Result<Committed> {
	let rows = async |map: &str| services.db[map].raw_keys().count().await;
	let leaves = leaves(services, room).await;
	let prefix = [room.as_bytes(), &[SEP]].concat();
	let leaf_rows = services.db["roomid_pduleaves"]
		.raw_keys_prefix(&prefix)
		.count()
		.await;

	let latest = services
		.timeline
		.latest_pdu_in_room(room)
		.await?
		.event_id;

	let count = services.timeline.get_pdu_count(&latest).await?;
	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let mappings = rows("eventid_pduid").await;
	let references = rows("referencedevents").await;
	let records = rows("roomeffectpdu_obligation").await;

	Ok(Committed {
		leaves,
		leaf_rows,
		latest,
		count,
		shortstatehash,
		mappings,
		references,
		records,
	})
}

/// A policy-signed send whose probe of a leaf fails is refused with the read's
/// error before its write.
///
/// The room is unlocked while its policy server signs, and a message lands
/// meanwhile, which the send does not cite: its band must probe that leaf. The
/// policy server is this server, backed off, so the signing round trip ends at
/// once and `fail_open` lets the send go on to its probe unsigned.
#[tokio::test]
async fn a_policy_signed_send_over_a_failed_reference_probe_writes_nothing() -> Result {
	let config = Figment::new().merge(("rooms.policy_server.fail_open", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice) = (room_id!("!signed:localhost"), alice());
	let via = services.globals.server_name();
	let policy = RoomPolicyEventContent::new(via.to_owned(), Base64::new(vec![1; 32]));
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice, &state_lock).await?;
	services
		.timeline
		.build_and_append_pdu(PduBuilder::state("", &policy), alice, room, &state_lock)
		.await?;

	drop(state_lock);
	services
		.federation
		.record_failure(via, Classification::Transient);

	let applies = services
		.event_handler
		.outgoing_policy(room, &TimelineEventType::RoomMessage, None)
		.await
		.is_some();

	let txn = RoomTxn {
		user_id: alice,
		device_id: None,
		txn_id: "signed".into(),
		room_id: room,
	};

	let scope = RoomScope::Send("m.room.message");
	let message = Message {
		pdu_builder: PduBuilder::timeline(&RoomMessageEventContent::text_plain("refused")),
		txn,
		scope,
		admin_channel: false,
	};

	let send_lock = services.timeline.lock_send(room).await;
	let state_lock = services.state.mutex.lock(room).await;
	let mut meanwhile = pin!(services.state.mutex.lock(room));

	// Queued now, the message takes the room before the send locks it again.
	assert!(poll_once(meanwhile.as_mut(), Waker::noop()).is_pending());
	services.pdu_metadata.reference_probe.fail();

	let sent = services
		.timeline
		.build_and_append_message(message, state_lock, &send_lock);

	let (sent, landed) = join(sent, land(services, room, meanwhile)).await;
	let (landed, at_landing) = landed?;
	let error = sent.expect_err("the send must be refused");
	let after = committed(services, room).await?;
	let response = services
		.transaction_ids
		.existing_room_txnid(txn, scope)
		.await;

	assert!(applies, "the room's policy server signs the send");
	assert_eq!(error.to_string(), failed_read().to_string(), "the probe's read error");
	assert_eq!(at_landing.leaves, [landed], "the message is the frontier the send found");
	assert_eq!(after, at_landing, "nothing of the send committed");
	assert!(response.is_missing(), "nor its transaction's response");

	Ok(())
}

/// Sends a message once `state_lock` resolves, and reads what the room has
/// committed before releasing the room.
///
/// The read comes while the refused send still waits for the room, so it is
/// the baseline that send must leave unchanged.
async fn land<Lock>(
	services: &Services,
	room: &RoomId,
	state_lock: Lock,
) -> Result<(OwnedEventId, Committed)>
where
	Lock: Future<Output = RoomMutexGuard>,
{
	let state_lock = state_lock.await;
	let landed = send(services, room, alice(), text("meanwhile"), &state_lock).await?;
	let committed = committed(services, room).await?;

	Ok((landed, committed))
}
