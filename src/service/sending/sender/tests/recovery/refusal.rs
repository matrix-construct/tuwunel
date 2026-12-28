use std::{
	cmp::Reverse,
	iter::once,
	time::{Duration, SystemTime},
};

use futures::StreamExt;
use ruma::OwnedServerName;
use tokio::time::Instant;
use tuwunel_core::{Config, Result, config::Figment, err};

use super::{
	super::{NewEvents, Selection},
	TransactionStatus, WakeQueue, Worker, completion, due_now, enqueue, fixture, pdu_id,
	service_fixture, tracking,
};
use crate::{
	federation::{Classification, ShouldAttempt},
	resolver::{cache::CachedDest, fed::FedDest},
	sending::{Destination, Msg, SendingEvent, Service},
	test_utils::amend,
};

#[tokio::test]
async fn forbidden_server_stays_queued_without_a_send() -> Result {
	let forbidden = [r"^refused\.example$"];
	let config = Figment::new().merge(("federation.forbidden_remote_server_names", forbidden));

	refused_destination_stays_queued(config, "refused.example", None).await
}

#[tokio::test]
async fn disabled_federation_stays_queued_without_a_send() -> Result {
	let config = Figment::new().merge(("federation.enable", false));

	refused_destination_stays_queued(config, "refused.example", None).await
}

#[tokio::test]
async fn denied_literal_stays_queued_without_a_send() -> Result {
	refused_destination_stays_queued(Figment::new(), "10.0.0.1:8448", None).await
}

#[tokio::test]
async fn denied_cached_route_stays_queued_without_a_send() -> Result {
	let socket = "10.0.0.1:8448"
		.parse()
		.expect("test socket parses");

	let route = CachedDest {
		dest: FedDest::Literal(socket),
		host: "refused.example".into(),
		expire: CachedDest::default_expire(),
		since: SystemTime::now(),
		srv: false,
	};

	refused_destination_stays_queued(Figment::new(), "refused.example", Some(route)).await
}

async fn refused_destination_stays_queued(
	config: Figment,
	server: &str,
	route: Option<CachedDest>,
) -> Result {
	let config = config.merge(("sending.workers", 1));
	let Some(fixture) = service_fixture(config).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let federation = &fixture.services.federation;
	let server: OwnedServerName = server.try_into()?;
	let dest = Destination::Federation(server.clone());

	if let Some(route) = route {
		fixture
			.services
			.resolver
			.cache
			.set_destination(&server, &route);
	}

	let mut worker = Worker::default(); // every phase takes &mut
	let started = Instant::now();

	assert_traffic_refused(sending, &dest, &mut worker).await;
	assert_eq!(sending.db.queued_requests(&dest).count().await, 3);
	assert!(!federation.peer_has_failures(&server).await);

	let window = Duration::from_secs(sending.server.config.sending.timeout);

	assert_refusal_wake(&mut worker.wakes, &dest, started, window);

	Ok(())
}

async fn assert_traffic_refused<'a>(
	sending: &'a Service,
	dest: &Destination,
	worker: &mut Worker<'a>,
) {
	let queued = (1..=3).map(|count| enqueue(sending, dest, SendingEvent::Pdu(pdu_id(count))));
	let flush = (Vec::new(), SendingEvent::Flush);

	for (queue_id, event) in queued.chain([flush]) {
		let msg = Msg { dest: dest.clone(), event, queue_id };

		sending.handle_request(msg, worker).await;

		assert!(worker.futures.is_empty());
		assert!(worker.statuses.is_empty());
		assert_eq!(worker.wakes.len(), 1);
	}
}

fn assert_refusal_wake(
	wakes: &mut WakeQueue,
	dest: &Destination,
	started: Instant,
	window: Duration,
) {
	let Reverse((deadline, armed)) = wakes.pop().expect("refusal wake");
	let elapsed = deadline.duration_since(started);
	let earliest = window.saturating_sub(Duration::from_secs(1));
	let latest = window
		.saturating_mul(2)
		.saturating_add(Duration::from_secs(2));

	assert_eq!(armed, *dest);
	assert!(elapsed >= earliest);
	assert!(elapsed < latest);
}

#[tokio::test]
async fn reenabled_federation_resumes_refused_destinations() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let retrying = Destination::Federation("retrying.example".try_into()?);
	let queued = Destination::Federation("queued.example".try_into()?);
	let active = enqueue(sending, &retrying, SendingEvent::Pdu(pdu_id(1)));
	let (queue_id, event) = enqueue(sending, &queued, SendingEvent::Pdu(pdu_id(2)));
	let msg = Msg { dest: queued.clone(), event, queue_id };
	let mut worker = Worker {
		wakes: [Reverse((Instant::now(), retrying.clone()))].into(),
		..tracking(&retrying, TransactionStatus::Retrying { tries: 1 })
	};

	sending.db.mark_as_active(once(&active));
	amend(&fixture.services, |config| with_federation(config, false))?;

	sending.handle_request(msg, &mut worker).await;

	sending.drain_due_wakes(&mut worker).await;

	assert!(worker.futures.is_empty());
	assert_eq!(worker.wakes.len(), 2);
	assert!(matches!(
		worker.statuses.get(&retrying),
		Some(TransactionStatus::Retrying { tries: 1 })
	));

	amend(&fixture.services, |config| with_federation(config, true))?;
	worker.wakes = due_now(worker.wakes);

	sending.drain_due_wakes(&mut worker).await;

	assert_eq!(worker.futures.len(), 2);
	assert_eq!(worker.wakes.peek(), None);
	assert!(matches!(
		worker.statuses.get(&retrying),
		Some(TransactionStatus::Running { tries: 1 })
	));

	assert!(matches!(
		worker.statuses.get(&queued),
		Some(TransactionStatus::Running { tries: 0 })
	));

	Ok(())
}

fn with_federation(mut config: Config, enable: bool) -> Config {
	config.federation.enable = enable;
	config
}

#[tokio::test]
async fn refused_traffic_arms_one_wake_and_preserves_status() -> Result {
	let Some(fixture) = fixture(false, -1).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let dest = Destination::Federation("refused.example".try_into()?);
	let Destination::Federation(server) = &dest else {
		unreachable!();
	};

	let peer = &fixture.services.federation;

	peer.record_failure(server, Classification::Transient);

	let ShouldAttempt::No { earliest_retry } = peer.should_attempt(server).await else {
		panic!("fixture peer refuses traffic");
	};

	let started = Instant::now();
	let remaining = earliest_retry
		.duration_since(SystemTime::now())
		.unwrap_or_default();

	for status in
		[TransactionStatus::Running { tries: 2 }, TransactionStatus::RunningForceRetry {
			tries: 2,
		}] {
		let mut worker = tracking(&dest, status); // every phase takes &mut
		let selection = sending
			.select_events(&dest, NewEvents::new(), &mut worker.statuses)
			.await?;

		assert!(matches!(selection, Selection::Busy));
		assert!(matches!(
			worker.statuses.get(&dest),
			Some(
				TransactionStatus::Running { tries: 2 }
					| TransactionStatus::RunningForceRetry { tries: 2 }
			)
		));

		assert!(worker.futures.is_empty());
		assert_eq!(worker.wakes.peek(), None);
	}

	let mut worker = Worker::default(); // every phase takes &mut

	assert_traffic_refused(sending, &dest, &mut worker).await;
	assert_refusal_wake(&mut worker.wakes, &dest, started, remaining);

	peer.record_success(server).await;
	let verdict = peer.should_attempt(server).await;

	assert!(matches!(verdict, ShouldAttempt::Yes));
	peer.record_failure(server, Classification::Transient);
	worker
		.statuses
		.insert(dest.clone(), TransactionStatus::Retrying { tries: 2 });

	let msg = Msg {
		dest: dest.clone(),
		event: SendingEvent::Flush,
		queue_id: Vec::new(),
	};

	sending.handle_request(msg, &mut worker).await;

	assert_eq!(worker.wakes.len(), 1);
	assert!(worker.futures.is_empty());
	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Retrying { tries: 2 })
	));

	peer.record_success(server).await;
	worker
		.statuses
		.insert(dest.clone(), TransactionStatus::Running { tries: 2 });

	worker.wakes.clear();

	sending
		.handle_response(completion(Ok(dest.clone())), &mut worker)
		.await;

	assert_eq!(worker.futures.len(), 1);
	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Running { tries: 0 })
	));

	worker.futures.clear();
	let failed = completion(Err((dest.clone(), err!("simulated delivery failure"))));

	sending.handle_response(failed, &mut worker).await;

	assert!(matches!(
		worker.statuses.get(&dest),
		Some(TransactionStatus::Retrying { tries: 1 })
	));

	assert_eq!(worker.wakes.len(), 1);

	Ok(())
}
