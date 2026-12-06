//! A crash right after an event's write keeps the push staged in it.
//!
//! After the restart the recipient's count, record and alert row and the
//! sender's badge row are all present, the record above the cursor of an email
//! pusher that had one, and a legacy pusher that had none still has none.

use std::{
	iter::once,
	pin::pin,
	process::exit,
	sync::Arc,
	task::{Wake, Waker},
};

use futures::StreamExt;
use ruma::{RoomId, room_id};
use tuwunel_core::Result;
use tuwunel_database::{Deserialized, Engine, serialize_to_vec};
use tuwunel_matrix::pdu::{PduCount, PduId, RawPduId};

use super::{
	ADDRESS, RECIPIENT_HTTP, SENDER_HTTP, alice, badge_after, bob, build, email_pusher,
	http_pusher, mail, mention, message, queue_prefix, room_with,
};
use crate::{
	Services,
	test_utils::{phased_fixture, poll_once},
};

/// Flushes the WAL and exits when the event-row watcher wakes.
///
/// The append's write waits in the WAL buffer until its cork flushes it, so the
/// flush comes first: the process stops once the write is durable, the point
/// from which its push must survive.
struct ExitAtWrite {
	engine: Arc<Engine>,
}

const LEGACY_ADDRESS: &str = "legacy@example.org";

/// A crash right after an event's write keeps its push: the count, the alert
/// and badge rows and the record are durable with the event, the record above
/// a pusher's cursor and within the frontier boot's scan reads.
///
/// A cursorless legacy pusher has no cursor after the restart, so boot
/// schedules nothing for it and the notification is not mailed.
#[tokio::test]
async fn a_crash_after_an_events_write_keeps_its_push() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| mail()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!crash:localhost");

	match phase {
		| 0 => crash_after_write(services, room).await,
		| _ => recovered(services, room).await,
	}
}

async fn crash_after_write(services: &Arc<Services>, room: &RoomId) -> Result {
	let (alice, bob) = (alice(), bob());

	room_with(services, room, alice, &[bob]).await?;
	email_pusher(services, bob, ADDRESS);
	email_pusher(services, bob, LEGACY_ADDRESS);
	http_pusher(services, bob, RECIPIENT_HTTP);
	http_pusher(services, alice, SENDER_HTTP);
	services
		.pusher
		.db
		.senderkey_emailcursor
		.put((bob, ADDRESS), services.globals.current_count());

	let state_lock = services.state.mutex.lock(room).await;
	let (pdu, json) = build(services, message(mention(bob))?, alice, room, &state_lock).await?;
	let exit = Arc::new(ExitAtWrite { engine: services.db.engine.clone() });
	let row_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	assert!(poll_once(row_watcher, &Waker::from(exit)).is_pending());

	services
		.timeline
		.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock)
		.await?;

	unreachable!("the process exits at the event's write");
}

async fn recovered(services: &Services, room: &RoomId) -> Result {
	let (alice, bob, pusher) = (alice(), bob(), &services.pusher);
	let records: Vec<_> = pusher
		.get_notifications(bob, None)
		.collect()
		.await;

	let [(count, notified)] = records.as_slice() else {
		panic!("one notification survived: {records:?}");
	};

	let pdu_id: RawPduId = PduId {
		shortroomid: notified.sroomid,
		count: PduCount::Normal(*count),
	}
	.into();

	let event = services.timeline.get_pdu_from_id(&pdu_id).await;
	let counted = services.db["userroomid_notificationcount"]
		.get_blocking(&serialize_to_vec((bob, room))?)
		.deserialized::<u64>()?;

	let alert = [queue_prefix(bob, RECIPIENT_HTTP), pdu_id.as_bytes().to_vec()].concat();
	let alerted = services.db["servernameevent_data"]
		.get_blocking(&alert)
		.is_ok();

	let kept = pusher.email_cursor(bob, ADDRESS).await?;
	let legacy = pusher.email_cursor(bob, LEGACY_ADDRESS).await?;

	assert!(event.is_ok(), "the event survived with it");
	assert_eq!(counted, 1, "with the recipient's count");
	assert!(alerted, "and its alert row");
	assert!(badge_after(services, alice, SENDER_HTTP, *count), "and the sender's badge row");
	assert!(kept.is_some_and(|kept| kept < *count), "above the kept cursor");
	assert!(*count <= services.globals.current_count(), "within boot's scan");
	assert!(legacy.is_none(), "the legacy pusher has no cursor");

	Ok(())
}

impl Wake for ExitAtWrite {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		self.engine.flush().expect("the WAL flushes");
		exit(0);
	}
}
