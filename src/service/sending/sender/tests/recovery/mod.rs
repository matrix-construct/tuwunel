mod liveness;
mod pending;
mod performance;
mod refusal;
mod unsignable;

use std::{cmp::Reverse, iter::once, time::Duration};

use http::StatusCode;
use ruma::{OwnedServerName, api::error::ErrorBody};
use serde_json::Value;
use tokio::time::Instant;
use tuwunel_core::{Error, Result, config::Figment};

use super::{
	SendingFutures, TransactionStatus, WakeQueue, Worker, booted, completion, due_now, enqueue,
	fixture::fixture, pdu_id, tracking,
};
use crate::{
	federation::ShouldAttempt,
	sending::{Destination, SendingEvent},
	test_utils::fixture as service_fixture,
};

#[tokio::test]
async fn content_rejection_arms_the_sender_curve() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let server: OwnedServerName = "rejected.example".try_into()?;
	let dest = Destination::Federation(server.clone());
	let mut worker = tracking(&dest, TransactionStatus::Running { tries: 1 }); // every phase takes &mut
	let started = Instant::now();
	let rejection = ErrorBody::Json(Value::Null).into_error(StatusCode::FORBIDDEN);
	let response = completion(Err((dest.clone(), Error::Federation(server.clone(), rejection))));

	sending
		.handle_response(response, &mut worker)
		.await;

	let verdict = fixture
		.services
		.federation
		.should_attempt(&server)
		.await;

	assert!(matches!(verdict, ShouldAttempt::Yes));

	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Retrying { tries: 2 })
	));

	assert_eq!(worker.wakes.len(), 1);

	let Reverse((due, armed)) = worker.wakes.peek().expect("failure retry");
	let delay = due.duration_since(started);

	assert_eq!(armed, &dest);
	assert!(delay >= Duration::from_secs(4 * sending.server.config.sending.timeout));
	assert!(delay < Duration::from_secs(8 * sending.server.config.sending.timeout + 1));

	worker
		.statuses
		.insert(dest.clone(), TransactionStatus::Running { tries: 2 });

	worker.wakes.clear();
	worker.wakes.push(Reverse((Instant::now(), dest)));
	sending.drain_due_wakes(&mut worker).await;

	assert!(worker.futures.is_empty());
	assert_eq!(worker.wakes.peek(), None);

	Ok(())
}

#[tokio::test]
async fn zero_timing_bounds_still_arm_a_retry() -> Result {
	let config = Figment::new()
		.merge(("sending.timeout", 0))
		.merge(("sending.retry_backoff_limit", 0));

	let Some(fixture) = service_fixture(config).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let server: OwnedServerName = "zero.example".try_into()?;
	let dest = Destination::Federation(server.clone());
	let mut worker = tracking(&dest, TransactionStatus::Running { tries: 0 }); // every phase takes &mut

	let started = Instant::now();
	let rejection = ErrorBody::Json(Value::Null).into_error(StatusCode::FORBIDDEN);
	let response = completion(Err((dest.clone(), Error::Federation(server, rejection))));

	sending
		.handle_response(response, &mut worker)
		.await;

	assert_eq!(worker.wakes.len(), 1);

	let Reverse((due, armed)) = worker.wakes.peek().expect("zero-bound retry");

	assert_eq!(armed, &dest);
	assert!(due.duration_since(started) >= Duration::from_secs(1));
	assert!(due.duration_since(started) < Duration::from_secs(4));

	Ok(())
}

#[tokio::test]
async fn stale_wakes_replay_once_while_retrying() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let dest = Destination::Federation("stale.example".try_into()?);
	let queued = enqueue(sending, &dest, SendingEvent::Pdu(pdu_id(1)));
	let due = || Reverse((Instant::now(), dest.clone()));
	let mut worker = Worker {
		wakes: [due(), due()].into(),
		..tracking(&dest, TransactionStatus::Retrying { tries: 3 })
	};

	sending.db.mark_as_active(once(&queued));
	sending.drain_due_wakes(&mut worker).await;

	assert_eq!(worker.futures.len(), 1);
	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Running { tries: 3 })
	));

	assert_eq!(worker.wakes.peek(), None);

	Ok(())
}
