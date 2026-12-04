use std::{cmp::Reverse, iter::once, time::Duration};

use futures::StreamExt;
use tokio::time::Instant;
use tuwunel_core::{Result, ruma::user_id};
use tuwunel_matrix::{PduCount, PduId, RawPduId};

use super::{
	SendingFutures, TransactionStatus, TransactionStatuses, WakeQueue, config, deadline,
	destination, enqueue, fixture, pdu_id,
};
use crate::sending::{
	Destination, SendingEvent, Service, data::QueueItem, sender::wake::is_armed,
};

const NONE: [QueueItem; 0] = [];

#[tokio::test]
async fn netburst_off_arms_push_alerts_and_appservices_but_leaves_badges() -> Result {
	let Some(fixture) = fixture(config(false, 0)).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let alert = push("alert");
	let badge = push("badge");
	let mixed = push("mixed");
	let bridge = appservice("bridge");
	let alert_row = enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(1)));
	let badge_row = enqueue(sending, &badge, SendingEvent::BadgeRefresh);

	// The PDU's key sorts after the badge's, so the badge leads `mixed`'s queue.
	enqueue(sending, &mixed, SendingEvent::BadgeRefresh);
	enqueue(sending, &mixed, SendingEvent::Pdu(trailing_pdu_id(2)));

	let bridge_row = enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(3)));
	let mut futures = SendingFutures::new(); // startup and wake state out-param
	let mut statuses = TransactionStatuses::new(); // startup and wake state out-param
	let mut wakes = WakeQueue::new(); // startup and wake state out-param
	let started = Instant::now();

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	let finished = Instant::now();

	assert!(futures.is_empty());
	assert!(statuses.is_empty());
	assert_eq!(wakes.len(), 3);
	assert!(!is_armed(&wakes, &badge));
	assert_paced(&wakes, &alert, 0, started, finished);
	assert_paced(&wakes, &mixed, 1, started, finished);
	assert_paced(&wakes, &bridge, 2, started, finished);

	let mut wakes = due_now(wakes); // wake state out-param

	sending
		.drain_due_wakes(&mut futures, &mut statuses, &mut wakes)
		.await;

	assert_eq!(futures.len(), 3);
	assert!(matches!(statuses.get(&bridge), Some(TransactionStatus::Running { tries: 0 })));
	assert_eq!(active(sending, &alert).await, [alert_row]);
	assert_eq!(active(sending, &mixed).await.len(), 2);
	assert_eq!(active(sending, &bridge).await, [bridge_row]);
	assert_eq!(queued(sending, &badge).await, [badge_row]);
	assert_eq!(queued(sending, &bridge).await, NONE);

	Ok(())
}

#[tokio::test]
async fn netburst_wakes_badges_at_once_and_arms_only_the_rest() -> Result {
	let Some(fixture) = fixture(config(true, 0)).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let alert = push("alert");
	let badge = push("badge");
	let mixed = push("mixed");
	let bridge = appservice("bridge");

	enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(1)));
	enqueue(sending, &badge, SendingEvent::BadgeRefresh);
	enqueue(sending, &mixed, SendingEvent::BadgeRefresh);
	enqueue(sending, &mixed, SendingEvent::Pdu(pdu_id(2)));
	enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(3)));

	let running = appservice("running");
	let old = enqueue(sending, &running, SendingEvent::Pdu(pdu_id(4)));

	sending.db.mark_as_active(once(&old));
	enqueue(sending, &running, SendingEvent::Pdu(pdu_id(5)));

	let mut futures = SendingFutures::new(); // startup state out-param
	let mut statuses = TransactionStatuses::new(); // startup state out-param
	let mut wakes = WakeQueue::new(); // startup state out-param
	let started = Instant::now();

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	let finished = Instant::now();

	assert_eq!(futures.len(), 3);
	assert!(matches!(statuses.get(&badge), Some(TransactionStatus::Running { tries: 0 })));
	assert!(matches!(statuses.get(&mixed), Some(TransactionStatus::Running { tries: 0 })));
	assert!(matches!(statuses.get(&running), Some(TransactionStatus::Running { tries: 0 })));
	assert_eq!(wakes.len(), 2);
	assert!(!is_armed(&wakes, &mixed));
	assert!(!is_armed(&wakes, &running));
	assert_paced(&wakes, &alert, 0, started, finished);
	assert_paced(&wakes, &bridge, 1, started, finished);

	Ok(())
}

#[tokio::test]
async fn netburst_off_zero_keep_drops_active_rows_and_arms_queued_ones() -> Result {
	zero_keep(false).await
}

#[tokio::test]
async fn netburst_on_zero_keep_drops_active_rows_and_arms_queued_ones() -> Result {
	zero_keep(true).await
}

async fn zero_keep(netburst: bool) -> Result {
	let config = config(netburst, 0).merge(("sending.startup_netburst_keep", 0));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let alert = push("alert");
	let badge = push("badge");
	let bridge = appservice("bridge");
	let old = enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(1)));

	sending.db.mark_as_active(once(&old));

	let successor = enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(2)));

	enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(3)));

	let badge_row = enqueue(sending, &badge, SendingEvent::BadgeRefresh);
	let mut futures = SendingFutures::new(); // startup state out-param
	let mut statuses = TransactionStatuses::new(); // startup state out-param
	let mut wakes = WakeQueue::new(); // startup state out-param
	let started = Instant::now();

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	let finished = Instant::now();

	assert!(futures.is_empty());
	assert!(statuses.is_empty());
	assert_eq!(wakes.len(), 2);
	assert_paced(&wakes, &alert, 0, started, finished);
	assert_paced(&wakes, &bridge, 1, started, finished);
	assert_eq!(active(sending, &bridge).await, NONE);
	assert_eq!(queued(sending, &bridge).await, [successor]);
	assert_eq!(queued(sending, &badge).await, [badge_row]);

	Ok(())
}

#[tokio::test]
async fn netburst_off_maintenance_arms_no_push_or_appservice_destination() -> Result {
	maintenance(false).await
}

#[tokio::test]
async fn netburst_on_maintenance_wakes_badges_and_arms_nothing() -> Result {
	maintenance(true).await
}

async fn maintenance(netburst: bool) -> Result {
	let config = config(netburst, 0).merge(("maintenance", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let pending = appservice("pending");
	let alert = push("alert");
	let badge = push("badge");
	let mixed = push("mixed");
	let bridge = appservice("bridge");
	let old = enqueue(sending, &pending, SendingEvent::Pdu(pdu_id(1)));

	sending.db.mark_as_active(once(&old));
	enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(2)));
	enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(3)));
	enqueue(sending, &badge, SendingEvent::BadgeRefresh);
	enqueue(sending, &mixed, SendingEvent::BadgeRefresh);
	enqueue(sending, &mixed, SendingEvent::Pdu(trailing_pdu_id(4)));

	let mut futures = SendingFutures::new(); // startup state out-param
	let mut statuses = TransactionStatuses::new(); // startup state out-param
	let mut wakes = WakeQueue::new(); // startup state out-param

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	assert_eq!(wakes.peek(), None);
	assert!(!statuses.contains_key(&alert));
	assert!(!statuses.contains_key(&bridge));

	match netburst {
		| true => {
			assert_eq!(futures.len(), 3);
			assert_eq!(statuses.len(), 3);
			for dest in [&pending, &badge, &mixed] {
				let status = statuses.get(dest);

				assert!(
					matches!(status, Some(TransactionStatus::Running { tries: 0 })),
					"{dest:?}"
				);
			}
		},
		| false => {
			assert!(futures.is_empty());
			assert_eq!(statuses.len(), 1);
			assert!(matches!(statuses.get(&pending), Some(TransactionStatus::Pending)));
		},
	}

	Ok(())
}

#[tokio::test]
async fn pending_generations_replay_before_their_queued_successors() -> Result {
	let Some(fixture) = fixture(config(false, 0)).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let alert = push("alert");
	let bridge = appservice("bridge");
	let old_alert = enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(1)));
	let old_bridge = enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(2)));

	sending
		.db
		.mark_as_active([&old_alert, &old_bridge].into_iter());

	let next_alert = enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(3)));
	let next_bridge = enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(4)));
	let mut futures = SendingFutures::new(); // startup and wake state out-param
	let mut statuses = TransactionStatuses::new(); // startup and wake state out-param
	let mut wakes = WakeQueue::new(); // startup and wake state out-param

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	assert!(futures.is_empty());
	assert!(matches!(statuses.get(&alert), Some(TransactionStatus::Pending)));
	assert!(matches!(statuses.get(&bridge), Some(TransactionStatus::Pending)));
	assert_eq!(wakes.len(), 2);

	let mut wakes = due_now(wakes); // wake state out-param

	sending
		.drain_due_wakes(&mut futures, &mut statuses, &mut wakes)
		.await;

	assert_eq!(futures.len(), 2);
	assert!(matches!(statuses.get(&bridge), Some(TransactionStatus::Running { tries: 0 })));
	assert_eq!(active(sending, &alert).await, [old_alert]);
	assert_eq!(active(sending, &bridge).await, [old_bridge]);
	assert_eq!(queued(sending, &alert).await, [next_alert]);
	assert_eq!(queued(sending, &bridge).await, [next_bridge]);

	Ok(())
}

#[tokio::test]
async fn an_armed_destination_keeps_its_wake_and_its_pace() -> Result {
	let Some(fixture) = fixture(config(false, 0)).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let alert = push("alert");
	let badge = push("badge");
	let bridge = appservice("bridge");

	enqueue(sending, &alert, SendingEvent::Pdu(pdu_id(1)));
	enqueue(sending, &badge, SendingEvent::Pdu(pdu_id(2)));
	enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(3)));

	// Two armed destinations sort before `bridge`: had both taken a pace slot,
	// `bridge` would take the third, whose window does not overlap the first's.
	let existing = Instant::now() + Duration::from_secs(100);
	let armed = [alert.clone(), badge.clone()].map(|dest| Reverse((existing, dest)));
	let mut wakes = armed.into(); // startup state out-param
	let mut futures = SendingFutures::new(); // startup state out-param
	let mut statuses = TransactionStatuses::new(); // startup state out-param
	let started = Instant::now();

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	let finished = Instant::now();

	assert_eq!(wakes.len(), 3);
	assert_eq!(deadline(&wakes, &alert), existing);
	assert_eq!(deadline(&wakes, &badge), existing);
	assert_paced(&wakes, &bridge, 0, started, finished);

	Ok(())
}

#[tokio::test]
async fn local_pace_starts_apart_from_federation() -> Result {
	let Some(fixture) = fixture(config(false, 0)).await? else {
		return Ok(());
	};

	let sending = &fixture.services.sending;
	let bridge = appservice("bridge");
	let servers = ["a.example", "b.example", "c.example", "d.example"];

	for (name, count) in servers.into_iter().zip(1..) {
		enqueue(sending, &destination(name), SendingEvent::Pdu(pdu_id(count)));
	}

	enqueue(sending, &bridge, SendingEvent::Pdu(pdu_id(5)));

	let mut futures = SendingFutures::new(); // startup state out-param
	let mut statuses = TransactionStatuses::new(); // startup state out-param
	let mut wakes = WakeQueue::new(); // startup state out-param
	let started = Instant::now();

	sending
		.startup_netburst(0, &mut futures, &mut statuses, &mut wakes)
		.await;

	let finished = Instant::now();

	assert_eq!(wakes.len(), 5);
	assert_paced(&wakes, &bridge, 0, started, finished);

	Ok(())
}

fn push(pushkey: &str) -> Destination {
	Destination::Push(user_id!("@user:localhost").to_owned(), pushkey.to_owned())
}

fn appservice(id: &str) -> Destination { Destination::Appservice(id.to_owned()) }

/// A PDU id whose queue key sorts after every count key.
fn trailing_pdu_id(count: u64) -> RawPduId {
	PduId {
		shortroomid: u64::MAX,
		count: PduCount::Normal(count),
	}
	.into()
}

/// Asserts a destination's wake is the `index`-th of the local boot pace.
///
/// The pace spaces destinations two seconds apart with no random offset; the
/// wake floors the delay at a second and adds whole-second jitter below the
/// greater of the delay and three seconds.
fn assert_paced(
	wakes: &WakeQueue,
	dest: &Destination,
	index: u64,
	started: Instant,
	finished: Instant,
) {
	let delay = Duration::from_secs(index.saturating_mul(2)).max(Duration::from_secs(1));
	let jitter = Duration::from_secs(delay.as_secs().max(3).saturating_sub(1));
	let earliest = started
		.checked_add(delay)
		.expect("earliest deadline");

	let latest = finished
		.checked_add(delay.saturating_add(jitter))
		.expect("latest deadline");

	let due = deadline(wakes, dest);

	assert!(due >= earliest, "{dest:?} index={index} due={due:?}");
	assert!(due <= latest, "{dest:?} index={index} due={due:?}");
}

fn due_now(wakes: WakeQueue) -> WakeQueue {
	let now = Instant::now();

	wakes
		.into_iter()
		.map(|Reverse((_, dest))| Reverse((now, dest)))
		.collect()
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
