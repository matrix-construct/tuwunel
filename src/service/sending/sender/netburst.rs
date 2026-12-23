use std::{
	collections::{BTreeMap, HashSet},
	iter::once,
	time::Duration,
};

use futures::{StreamExt, TryStreamExt, future::ready};
use tuwunel_core::{
	implement,
	itertools::Itertools,
	utils::{
		BoolExt, IterStream, ReadyExt, future::OptionFutureExt, option::OptionExt,
		rand::secs as rand_secs, stream::TryIgnore, time::now_millis,
	},
	warn,
};
use tuwunel_matrix::pdu::RawPduId;

use super::{
	SendingFutures, TransactionStatus, TransactionStatuses, WakeQueue,
	wake::{arm_wake, arm_wake_in, is_armed},
};
use crate::{
	federation::ShouldAttempt,
	sending::{Destination, Msg, SendingEvent, Service, data::QueueItem},
};

type Txns = BTreeMap<Destination, Vec<QueueItem>>;
type StickyIds = HashSet<RawPduId>;

const BOOT_ARM_PACE: Duration = Duration::from_secs(2);

#[implement(Service)]
#[tracing::instrument(
	name = "netburst",
	level = "debug",
	skip_all,
	fields(
		futures = %futures.len(),
	),
)]
pub(super) async fn startup_netburst<'a>(
	&'a self,
	id: usize,
	futures: &mut SendingFutures<'a>,
	statuses: &mut TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let netburst = self.server.config.sending.startup_netburst;
	let keep = usize::try_from(self.server.config.sending.startup_netburst_keep).ok();
	// A read-only engine cannot drop or demote a row, so nothing is trimmed there.
	let trim = keep.filter(|_| self.db.db.is_read_only().is_false());
	// Only an overflow consults it, and nothing overflows without a limit.
	let sticky: StickyIds = trim
		.is_some()
		.then_async(|| {
			self.services
				.sticky
				.unexpired_ids(now_millis())
				.collect()
		})
		.await
		.unwrap_or_default();

	let txns = self
		.db
		.active_requests()
		.ready_filter(|(_, _, dest)| self.shard_id(dest) == id)
		.ready_fold(Txns::new(), |txns, (key, event, dest)| {
			let len = txns.get(&dest).map_or(0, Vec::len);

			match trim {
				// MSC4354: an unexpired sticky event is never dropped for volume.
				| Some(limit) if len >= limit && is_sticky(&event, &sticky) => {
					self.db.demote(once(&(key, event)), None);
					txns
				},
				| Some(limit) if len >= limit => {
					warn!(?dest, key = %String::from_utf8_lossy(&key), "Dropping unsent event");
					self.db.delete_active_request(&key);
					txns
				},
				| _ => batched(txns, dest, (key, event)),
			}
		})
		.await;

	txns.into_iter()
		.filter(|(_, items)| !items.is_empty())
		.for_each(|(dest, items)| {
			let status = match netburst {
				| true => TransactionStatus::Running { tries: 0 },
				| false => TransactionStatus::Pending,
			};

			statuses.insert(dest.clone(), status);
			if !netburst {
				self.mark_pending(&dest);
			}

			if netburst {
				futures.push(self.send_events(dest, items, None));
			}
		});

	let arming = self.server.config.maintenance.is_false();

	if arming {
		self.arm_inherited_destinations(id, statuses, wakes)
			.await;
	}

	// Active transaction generations must own their queued successors before
	// queued-only badge destinations are woken.
	if netburst && keep != Some(0) {
		self.wake_queued_badges(id, futures, statuses, wakes)
			.await;
	}

	// After the badge scan, so the statuses it installed exclude its destinations.
	if arming {
		self.arm_inherited_local(id, statuses, wakes)
			.await;
	}
}

#[implement(Service)]
fn mark_pending(&self, dest: &Destination) {
	if let Destination::Federation(server) = dest {
		self.stalled
			.lock()
			.expect("locked")
			.insert(server.clone(), None);
	}
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn arm_inherited_destinations(
	&self,
	id: usize,
	statuses: &TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let pending = statuses
		.iter()
		.filter(|(_, status)| matches!(status, TransactionStatus::Pending))
		.filter(|(dest, _)| matches!(dest, Destination::Federation(_)))
		.map(|(dest, _)| dest.clone())
		.stream();

	let queued = self
		.db
		.queued_federation_destinations(|server| self.federation_shard_id(server) == id)
		.inspect_err(|error| warn!(%error, "Queued federation discovery failed"))
		.ignore_err()
		.ready_filter(|dest| !statuses.contains_key(dest));

	pending
		.chain(queued)
		.fold((0_u64, wakes), async move |(index, wakes), dest| {
			let index = self.arm_startup_wake(dest, index, wakes).await;

			(index, wakes)
		})
		.await;
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn arm_startup_wake(
	&self,
	dest: Destination,
	index: u64,
	wakes: &mut WakeQueue,
) -> u64 {
	if is_armed(wakes, &dest) {
		return index;
	}

	let Destination::Federation(server) = &dest else {
		return index;
	};

	let verdict = self
		.refused_recheck(server)
		.await
		.map_async(|earliest_retry| ready(ShouldAttempt::No { earliest_retry }))
		.unwrap_or_else_async(|| self.services.federation.should_attempt(server))
		.await;

	match verdict {
		| ShouldAttempt::No { earliest_retry } => {
			arm_wake(wakes, dest, earliest_retry);
			index
		},
		| ShouldAttempt::Yes | ShouldAttempt::Deprioritize => {
			let delay = boot_delay(self.server.config.sending.timeout, index);

			arm_wake_in(wakes, dest, delay);
			index.saturating_add(1)
		},
	}
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn wake_queued_badges<'a>(
	&'a self,
	id: usize,
	futures: &mut SendingFutures<'a>,
	statuses: &mut TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let destinations: Vec<_> = self
		.db
		.queued_badge_refresh_destinations()
		.ready_filter(|dest| self.shard_id(dest) == id)
		.collect()
		.await;

	for dest in destinations.into_iter().sorted_unstable().dedup() {
		let msg = Msg {
			dest,
			event: SendingEvent::BadgeRefresh,
			queue_id: Vec::new(),
		};

		self.handle_request(msg, futures, statuses, wakes)
			.await;
	}
}

/// Arms this worker's inherited push and appservice destinations.
///
/// `Pending` generations come first, then queued-only destinations in key
/// order, paced by their own index from zero; a destination already armed keeps
/// its wake and consumes no pacing slot.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn arm_inherited_local(
	&self,
	id: usize,
	statuses: &TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let pending = statuses
		.iter()
		.filter(|(_, status)| matches!(status, TransactionStatus::Pending))
		.filter(|(dest, _)| !matches!(dest, Destination::Federation(_)))
		.map(|(dest, _)| dest.clone())
		.stream();

	let queued = self
		.db
		.queued_local_destinations(|dest| {
			self.shard_id(dest) == id && !statuses.contains_key(dest)
		})
		.inspect_err(|error| warn!(%error, "Queued push and appservice discovery failed"))
		.ignore_err();

	pending
		.chain(queued)
		.ready_fold((0_u64, wakes), |(index, wakes), dest| {
			(arm_local_wake(wakes, dest, index), wakes)
		})
		.await;
}

fn is_sticky(event: &SendingEvent, sticky: &StickyIds) -> bool {
	matches!(event, SendingEvent::Pdu(pdu_id) if sticky.contains(pdu_id))
}

fn batched(mut txns: Txns, dest: Destination, item: QueueItem) -> Txns {
	txns.entry(dest).or_default().push(item);
	txns
}

fn boot_delay(timeout: u64, index: u64) -> Duration {
	let offset = match timeout {
		| 0 => Duration::ZERO,
		| _ => rand_secs(0..timeout),
	};

	offset.saturating_add(paced(index))
}

fn arm_local_wake(wakes: &mut WakeQueue, dest: Destination, index: u64) -> u64 {
	if is_armed(wakes, &dest) {
		return index;
	}

	arm_wake_in(wakes, dest, paced(index));
	index.saturating_add(1)
}

fn paced(index: u64) -> Duration {
	Duration::from_secs(index.saturating_mul(BOOT_ARM_PACE.as_secs()))
}
