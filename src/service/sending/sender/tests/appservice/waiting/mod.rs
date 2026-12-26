use std::{cmp::Reverse, iter::once, mem::take, slice::from_ref, time::Duration};

use futures::StreamExt;
use tokio::time::Instant;
use tuwunel_core::{Result, config::Figment, implement};

use super::super::{
	TransactionStatus, Worker, active, booted, delivered, due_now, enqueue, fixture::fixture,
	pdu_id, queued, tracking,
};
use crate::{
	sending::{Destination, Msg, SendingEvent, Service, data::QueueItem},
	test_utils::fixture as service_fixture,
};

/// A bridge that is down, with its failed transaction still stored.
///
/// Its registration is missing, so every transaction to it fails.
struct Down<'a> {
	sending: &'a Service,
	dest: Destination,
	worker: Worker<'a>,

	/// The event of the failed transaction.
	old: QueueItem,
}

const BRIDGE: &str = "down";

/// The longest wait before a retry.
///
/// The delay ends at 32 seconds, and its random part stays a second under that.
const LONGEST: Duration = Duration::from_secs(63);

/// An event that arrives while a bridge waits for its retry waits with it.
///
/// The retry comes with the timer and carries the failed transaction alone. The
/// new event follows once that is delivered.
#[tokio::test]
async fn a_new_event_waits_for_the_retry() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let mut down = Down::new(&fixture.services.sending).await; // every phase takes &mut
	let due = down.due();
	let new = down.event(2).await;

	assert!(down.worker.futures.is_empty(), "the event started a retry");
	assert_eq!(down.due(), due);
	assert_eq!(down.worker.wakes.len(), 1);
	assert!(matches!(down.status(), Some(TransactionStatus::Retrying { tries: 1 })));
	assert_eq!(active(down.sending, &down.dest).await, from_ref(&down.old));
	assert_eq!(queued(down.sending, &down.dest).await, from_ref(&new));

	down.wake().await;

	down.retries();
	assert_eq!(active(down.sending, &down.dest).await, from_ref(&down.old));
	assert_eq!(queued(down.sending, &down.dest).await, from_ref(&new));

	let keys = vec![down.old.0.clone()];

	down.worker.futures.clear();
	down.sending
		.handle_response(delivered(&down.dest, keys), &mut down.worker)
		.await;

	assert_eq!(down.worker.futures.len(), 1);
	assert_eq!(active(down.sending, &down.dest).await, [new]);

	Ok(())
}

/// Expects the failed transaction in flight for a second time.
///
/// Only that one may be: an appservice gets one transaction at a time.
#[implement(Down, params = "<'_>")]
fn retries(&self) {
	assert_eq!(self.worker.futures.len(), 1);
	assert!(matches!(self.status(), Some(TransactionStatus::Running { tries: 1 })));
}

/// A successful ping ends a bridge's wait at once.
///
/// The event that arrived meanwhile stays behind the failed transaction.
#[tokio::test]
async fn a_ping_ends_the_wait() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let mut down = Down::new(&fixture.services.sending).await; // every phase takes &mut
	let new = down.event(2).await;

	down.sending.flush_appservice(BRIDGE.into())?;

	let flush = down.sending.channels[0]
		.1
		.try_recv()
		.expect("the ping's flush");

	down.sending
		.handle_request(flush, &mut down.worker)
		.await;

	assert_eq!(down.worker.futures.len(), 1);
	assert!(matches!(down.status(), Some(TransactionStatus::Running { tries: 1 })));
	assert_eq!(active(down.sending, &down.dest).await, from_ref(&down.old));
	assert_eq!(queued(down.sending, &down.dest).await, [new]);

	Ok(())
}

/// A bridge whose transaction fails has a timer, though one ran out meanwhile.
///
/// The timer that runs out during a transaction does nothing, and no event ends
/// the wait, so the failure has to set another.
#[tokio::test]
async fn a_failed_bridge_always_has_a_timer() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let mut down = Down::new(&fixture.services.sending).await; // every phase takes &mut

	down.wake().await;

	let armed = Reverse((Instant::now(), down.dest.clone()));

	down.worker.wakes.push(armed);
	down.wake().await;

	assert_eq!(down.worker.wakes.peek(), None);
	assert_eq!(down.worker.futures.len(), 1, "one transaction at a time");

	down.fail().await;

	assert!(down.worker.futures.is_empty());
	assert_eq!(down.worker.wakes.len(), 1);

	down.wake().await;

	assert_eq!(down.worker.futures.len(), 1);
	assert!(matches!(down.status(), Some(TransactionStatus::Running { tries: 2 })));

	Ok(())
}

/// A bridge that waits its turn from the start is retried on its own time.
///
/// Its turn is over a minute away behind the other destinations. A live event
/// goes out before it, and when that fails the far turn does not stand in for
/// the retry's timer.
#[tokio::test]
async fn a_distant_turn_at_the_start_delays_no_retry() -> Result {
	let config = Figment::new()
		.merge(("sending.startup_netburst", false))
		.merge(("sending.workers", 1));

	let Some(fixture) = service_fixture(config).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;

	for ahead in 0..50 {
		let ahead = Destination::Appservice(format!("ahead{ahead:02}"));

		enqueue(sending, &ahead, SendingEvent::Pdu(pdu_id(1)));
	}

	let dest = Destination::Appservice(BRIDGE.into());
	let old = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));
	let worker = booted(sending, 0).await;
	let mut down = Down { sending, dest, worker, old }; // every phase takes &mut

	down.worker
		.wakes
		.retain(|Reverse((_, dest))| *dest == down.dest);

	assert!(down.due() > Instant::now() + LONGEST, "the turn is not far off");

	down.event(2).await;
	down.fail().await;

	assert_eq!(down.worker.wakes.len(), 2);
	assert!(down.due() <= Instant::now() + LONGEST, "the retry waits for the turn");

	down.wake().await;

	down.retries();

	Ok(())
}

#[implement(Down, generics = "<'a>", params = "<'a>")]
async fn new(sending: &'a Service) -> Self {
	let dest = Destination::Appservice(BRIDGE.into());
	let old = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));

	sending.db.mark_as_active(once(&old));

	let worker = tracking(&dest, TransactionStatus::Running { tries: 0 });
	let transaction = sending.send_events(dest.clone(), vec![old.clone()], None);

	worker.futures.push(transaction);

	let mut down = Self { sending, dest, worker, old };

	down.fail().await;
	down
}

#[implement(Down, params = "<'_>")]
async fn fail(&mut self) {
	let response = self
		.worker
		.futures
		.next()
		.await
		.expect("a transaction is in flight");

	response
		.result
		.as_ref()
		.expect_err("the bridge is down");

	self.sending
		.handle_response(response, &mut self.worker)
		.await;
}

#[implement(Down, params = "<'_>")]
async fn event(&mut self, count: u64) -> QueueItem {
	let new = enqueue(self.sending, &self.dest, SendingEvent::Pdu(pdu_id(count)));
	let (queue_id, event) = new.clone();
	let msg = Msg { dest: self.dest.clone(), event, queue_id };

	self.sending
		.handle_request(msg, &mut self.worker)
		.await;

	new
}

#[implement(Down, params = "<'_>")]
async fn wake(&mut self) {
	self.worker.wakes = due_now(take(&mut self.worker.wakes));
	self.sending
		.drain_due_wakes(&mut self.worker)
		.await;
}

#[implement(Down, params = "<'_>")]
fn due(&self) -> Instant {
	self.worker
		.wakes
		.peek()
		.expect("a timer is set")
		.0
		.0
}

#[implement(Down, params = "<'_>")]
#[inline]
fn status(&self) -> Option<&TransactionStatus> { self.worker.statuses.get(&self.dest) }
