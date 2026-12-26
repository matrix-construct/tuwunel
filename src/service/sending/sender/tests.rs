mod appservice;
mod cleanup;
mod fixture;
mod ordering;
mod queue;
mod recovery;
mod startup;

use std::{cmp::Reverse, iter::once, time::Duration};

use futures::StreamExt;
use http::StatusCode;
use ruma::{
	OwnedServerName,
	api::error::{ErrorBody, ErrorKind, LimitExceededErrorData, RetryAfter},
};
use serde_json::Value;
use tokio::time::Instant;
use tuwunel_core::{Err, Error, Result};

use self::fixture::fixture;
use super::{
	NewEvents, SendingFutures, TransactionStatus, TransactionStatuses, WakeQueue, Worker,
	dispatch::{Completion, SendingResult},
	select::Selection,
};
use crate::{
	sending::{
		Destination, SendingEvent, Service,
		data::{Keys, QueueItem},
	},
	test_utils::pdu_id,
};

#[tokio::test]
async fn restart_replays_active_before_queued_successors() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let active = &sending.db.db["servercurrentevent_data"];
	let queued = &sending.db.db["servernameevent_data"];
	let old_id = pdu_id(1);
	let new_id = pdu_id(2);
	let destinations = [
		Destination::Appservice("restart".into()),
		Destination::Push("@u:localhost".try_into()?, "key".into()),
	];

	for dest in destinations {
		let old = enqueue(sending, &dest, SendingEvent::Pdu(old_id));

		sending.db.mark_as_active(once(&old));

		let successor = enqueue(sending, &dest, SendingEvent::Pdu(new_id));

		let mut worker = booted(sending, 0).await; // every phase takes &mut

		assert!(worker.futures.is_empty());
		assert!(matches!(worker.statuses.get(&dest), Some(TransactionStatus::Pending)));

		let payload = || [successor.clone()].into();
		let events = sending
			.select_events(&dest, payload(), &mut worker.statuses)
			.await?;

		assert_eq!(events, Selection::Events(vec![old.clone()]));
		assert!(matches!(
			worker.statuses.get(&dest),
			Some(TransactionStatus::Running { tries: 0 })
		));

		assert!(
			sending
				.select_events(&dest, payload(), &mut worker.statuses)
				.await?
				.eq(&Selection::Busy)
		);

		queued.exists(&successor.0).await?;
		active.exists(&old.0).await?;

		sending
			.handle_response(delivered(&dest, vec![old.0.clone()]), &mut worker)
			.await;

		assert_eq!(worker.futures.len(), 1);
		assert!(
			active
				.get(&old.0)
				.await
				.is_err_and(|error| error.is_not_found())
		);

		active.exists(&successor.0).await?;
		assert!(
			queued
				.get(&successor.0)
				.await
				.is_err_and(|error| error.is_not_found())
		);

		active.remove(&successor.0);
	}

	Ok(())
}

async fn booted(sending: &Service, id: usize) -> Worker<'_> {
	let mut worker = Worker::default(); // startup_netburst takes &mut

	sending.startup_netburst(id, &mut worker).await;
	worker
}

#[tokio::test]
async fn restart_retains_the_configured_active_limit() -> Result {
	let Some(fixture) = fixture(false, 1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let dest = Destination::Appservice("trim".into());
	let first_id = pdu_id(1);
	let first = enqueue(sending, &dest, SendingEvent::Pdu(first_id));
	let second = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(2)));
	let active = &sending.db.db["servercurrentevent_data"];

	sending
		.db
		.mark_as_active([first.clone(), second.clone()].iter());

	let Worker { futures, mut statuses, .. } = booted(sending, 0).await;

	assert!(futures.is_empty());
	assert!(matches!(statuses.get(&dest), Some(TransactionStatus::Pending)));
	active.exists(&first.0).await?;
	assert!(
		active
			.get(&second.0)
			.await
			.is_err_and(|error| error.is_not_found())
	);

	let events = sending
		.select_events(&dest, NewEvents::new(), &mut statuses)
		.await?;

	assert_eq!(events, Selection::Events(vec![first]));

	Ok(())
}

#[tokio::test]
async fn enabled_netburst_keeps_active_ownership() -> Result {
	let Some(fixture) = fixture(true, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let dest = Destination::Appservice("netburst".into());
	let old = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));

	sending.db.mark_as_active(once(&old));
	let Worker { futures, mut statuses, .. } = booted(sending, 0).await;

	assert_eq!(futures.len(), 1);
	assert!(matches!(statuses.get(&dest), Some(TransactionStatus::Running { tries: 0 })));
	assert!(
		sending
			.select_events(&dest, NewEvents::new(), &mut statuses)
			.await?
			.eq(&Selection::Busy)
	);

	sending.db.db["servercurrentevent_data"]
		.exists(&old.0)
		.await?;

	Ok(())
}

#[tokio::test]
async fn zero_keep_drops_every_active_row_without_redelivery() -> Result {
	let Some(fixture) = fixture(true, 0).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let active = &sending.db.db["servercurrentevent_data"];
	let destinations = [
		Destination::Appservice("zero".into()),
		Destination::Push("@u:localhost".try_into()?, "zero".into()),
	];

	let rows: Vec<_> = destinations
		.iter()
		.map(|dest| enqueue(sending, dest, SendingEvent::Pdu(pdu_id(1))))
		.collect();

	sending.db.mark_as_active(rows.iter());
	let Worker { futures, statuses, .. } = booted(sending, 0).await;

	assert!(futures.is_empty());
	assert!(statuses.is_empty());
	for (key, _) in &rows {
		assert!(
			active
				.get(key)
				.await
				.is_err_and(|error| error.is_not_found())
		);
	}

	Ok(())
}

#[tokio::test]
async fn failure_streak_survives_replays() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let server: OwnedServerName = "remote.example".try_into()?;
	let dest = Destination::Federation(server.clone());
	let head = SendingEvent::Pdu(pdu_id(1));
	let mut worker = Worker::default(); // every phase takes &mut

	for (before, after, id) in [(0, 1, 1), (1, 2, 2), (2, 3, 3)] {
		let queued = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(id)));
		let events = sending
			.select_events(&dest, [queued].into(), &mut worker.statuses)
			.await?;

		assert!(matches!(events, Selection::Events(items) if carries(&items, &head)));
		assert!(matches!(
			worker.statuses.get(&dest),
			Some(&TransactionStatus::Running { tries }) if tries == before
		));

		let rejection = ErrorBody::Json(Value::Null).into_error(StatusCode::FORBIDDEN);
		let rejected = Err((dest.clone(), Error::Federation(server.clone(), rejection)));

		sending
			.handle_response(completion(rejected), &mut worker)
			.await;

		assert!(matches!(
			worker.statuses.get(&dest),
			Some(&TransactionStatus::Retrying { tries }) if tries == after
		));
	}

	let Selection::Events(items) = sending
		.select_events(&dest, NewEvents::new(), &mut worker.statuses)
		.await?
	else {
		return Err!("the rejected batch replays");
	};

	assert!(carries(&items, &head));
	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Running { tries: 3 })
	));

	let keys = items.into_iter().map(|(key, _)| key).collect();

	sending
		.handle_response(delivered(&dest, keys), &mut worker)
		.await;

	let active: Vec<_> = sending
		.db
		.active_requests_for(&dest)
		.collect()
		.await;

	assert!(!carries(&active, &head));
	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Running { tries: 0 })
	));

	Ok(())
}

/// A push failure asking for a wait longer than the curve holds the pusher
/// that long.
///
/// Its one wake is due no earlier, so the retry waits the whole hold.
#[tokio::test]
async fn push_failure_keeps_the_retry_hold() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let dest = Destination::Push("@user:localhost".try_into()?, "hold".into());
	let hold = Duration::from_hours(1);
	let queued = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));
	let retry_after = Some(RetryAfter::Delay(hold));
	let kind = ErrorKind::LimitExceeded(LimitExceededErrorData { retry_after });
	let throttled = Error::Request(kind, "Slow down.".into(), StatusCode::TOO_MANY_REQUESTS);
	let started = Instant::now();
	let statuses = select_queued(sending, &dest, queued).await?;
	let Worker { statuses, wakes, .. } =
		fail_transaction(sending, &dest, statuses, throttled).await;

	let due = wakes.peek().map(|Reverse((due, _))| *due);

	assert!(matches!(
		statuses.get(&dest),
		Some(&TransactionStatus::Failed { tries: 1, hold: held, .. }) if held == hold
	));

	assert_eq!(wakes.len(), 1, "one wake for the failure");
	assert!(due.is_some_and(|due| due >= started + hold), "{due:?}");

	Ok(())
}

/// Selects a destination's queued event, returning the statuses it leaves.
async fn select_queued(
	sending: &Service,
	dest: &Destination,
	queued: QueueItem,
) -> Result<TransactionStatuses> {
	let mut statuses = TransactionStatuses::new();
	let Selection::Events(_) = sending
		.select_events(dest, [queued].into(), &mut statuses)
		.await?
	else {
		return Err!("the queued event is selected");
	};

	Ok(statuses)
}

/// Fails a destination's selected transaction with `error`.
///
/// Returns the worker state the failure leaves behind.
async fn fail_transaction<'a>(
	sending: &'a Service,
	dest: &Destination,
	statuses: TransactionStatuses,
	error: Error,
) -> Worker<'a> {
	let mut worker = Worker { statuses, ..Worker::default() }; // every phase takes &mut
	let failed = completion(Err((dest.clone(), error)));

	sending.handle_response(failed, &mut worker).await;
	worker
}

pub(super) fn tracking<'a>(dest: &Destination, status: TransactionStatus) -> Worker<'a> {
	Worker {
		statuses: [(dest.clone(), status)].into(),
		..Worker::default()
	}
}

fn due_now(wakes: WakeQueue) -> WakeQueue {
	let now = Instant::now();

	wakes
		.into_iter()
		.map(|Reverse((_, dest))| Reverse((now, dest)))
		.collect()
}

pub(super) fn enqueue(sending: &Service, dest: &Destination, event: SendingEvent) -> QueueItem {
	let key = sending
		.db
		.queue_requests(once((&event, dest)))
		.pop()
		.expect("one queued event");

	(key, event)
}

async fn active(sending: &Service, dest: &Destination) -> Vec<QueueItem> {
	sending
		.db
		.active_requests_for(dest)
		.collect()
		.await
}

async fn queued(sending: &Service, dest: &Destination) -> Vec<QueueItem> {
	sending.db.queued_requests(dest).collect().await
}

pub(super) fn delivered(dest: &Destination, keys: Keys) -> Completion {
	Completion { keys, ..completion(Ok(dest.clone())) }
}

fn carries(items: &[QueueItem], event: &SendingEvent) -> bool {
	items.iter().any(|(_, carried)| carried == event)
}

fn completion(result: SendingResult) -> Completion {
	Completion { result, keys: Keys::new(), split: None }
}
