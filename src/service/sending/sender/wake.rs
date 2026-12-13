#[cfg(test)]
mod tests;

use std::{
	cmp::Reverse,
	time::{Duration, SystemTime},
};

use ruma::OwnedServerName;
use tokio::time::Instant;
use tuwunel_core::{
	Error, error,
	error::error_chain,
	implement, trace,
	utils::{
		BoolExt, exponential_backoff_remaining_held_secs, exponential_backoff_remaining_secs,
		rand::secs as rand_secs, time::now_secs,
	},
	warn,
};

use super::{SendingFutures, TransactionStatus, TransactionStatuses, WakeQueue};
use crate::{
	federation::ShouldAttempt,
	sending::{Destination, Msg, SendingEvent, Service},
};

const PUSH_FAILURE_STREAK: u32 = 4;
const APPSERVICE_RETRY_BASE: u64 = 2;
const APPSERVICE_RETRY_MAX_SECS: u64 = 512;
const WAKE_OVERFLOW_DELAY: Duration = Duration::from_hours(365 * 24);

#[implement(Service)]
pub(super) async fn drain_due_wakes<'a>(
	&'a self,
	futures: &mut SendingFutures<'a>,
	statuses: &mut TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let now = Instant::now();

	while wakes
		.peek()
		.is_some_and(|Reverse((due, _))| *due <= now)
	{
		let Reverse((_, dest)) = wakes.pop().expect("peeked entry");

		self.handle_wake(dest, futures, statuses, wakes)
			.await;
	}
}

#[implement(Service)]
#[tracing::instrument(name = "wake", level = "debug", skip_all)]
async fn handle_wake<'a>(
	&'a self,
	dest: Destination,
	futures: &mut SendingFutures<'a>,
	statuses: &mut TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let status = statuses.get(&dest);

	if matches!(
		status,
		Some(TransactionStatus::Running { .. } | TransactionStatus::RunningForceRetry { .. })
	) {
		return;
	}

	if matches!(
		(&dest, status),
		(Destination::Push(..), Some(TransactionStatus::Retrying { .. }))
	) {
		trace!(?dest, "Dropping push wake while retry is in flight");
		return;
	}

	if let (Destination::Push(..), Some(remaining)) = (&dest, self.push_backoff_remaining(status))
	{
		if is_armed(wakes, &dest) {
			trace!(?dest, "Dropping stale push wake");
		} else {
			trace!(?dest, ?remaining, "Re-arming early push wake");
			arm_wake_in(wakes, dest, remaining);
		}

		return;
	}

	match dest {
		| dest @ (Destination::Appservice(_) | Destination::Push(..)) =>
			self.handle_force_retry(dest, futures, statuses, wakes)
				.await,
		| Destination::Federation(server) =>
			self.handle_federation_wake(server, futures, statuses, wakes)
				.await,
	}
}

/// Arms an appservice's failure retry unless a wake for it is due within the
/// retry's window.
///
/// A wake due after the latest deadline the retry could draw, such as a startup
/// wake at a high pacing index, does not hold the retry back.
pub(super) fn arm_appservice_wake(wakes: &mut WakeQueue, dest: Destination, tries: u32) {
	let delay = appservice_delay(tries);

	if is_armed_by(wakes, &dest, latest_deadline(delay)) {
		return;
	}

	arm_wake_in(wakes, dest, delay);
}

fn appservice_delay(tries: u32) -> Duration {
	let exponent = tries.min(APPSERVICE_RETRY_MAX_SECS.ilog(APPSERVICE_RETRY_BASE));

	Duration::from_secs(APPSERVICE_RETRY_BASE.pow(exponent))
}

#[implement(Service)]
async fn handle_federation_wake<'a>(
	&'a self,
	server: OwnedServerName,
	futures: &mut SendingFutures<'a>,
	statuses: &mut TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let should_attempt = self
		.services
		.federation
		.should_attempt(&server)
		.await;

	let dest = Destination::Federation(server);

	match should_attempt {
		| ShouldAttempt::No { earliest_retry } => arm_wake(wakes, dest, earliest_retry),
		| _ => {
			let msg = Msg {
				dest,
				event: SendingEvent::Flush,
				queue_id: Vec::new(),
			};

			self.handle_request(msg, futures, statuses, wakes)
				.await;
		},
	}
}

#[implement(Service)]
pub(super) async fn arm_federation_wake(
	&self,
	server: OwnedServerName,
	tries: u32,
	wakes: &mut WakeQueue,
) {
	let verdict = self
		.services
		.federation
		.should_attempt(&server)
		.await;

	let dest = Destination::Federation(server);

	match verdict {
		| ShouldAttempt::No { earliest_retry } => arm_wake(wakes, dest, earliest_retry),
		| _ => {
			let delay = exponential_backoff_remaining_secs(
				self.server.config.sending.timeout,
				self.server.config.sending.retry_backoff_limit,
				Duration::ZERO,
				tries,
			)
			.unwrap_or_default();

			arm_wake_in(wakes, dest, delay);
		},
	}
}

#[implement(Service)]
pub(super) fn arm_push_wake(
	&self,
	dest: Destination,
	error: &Error,
	statuses: &TransactionStatuses,
	wakes: &mut WakeQueue,
) {
	let Some(status @ TransactionStatus::Failed { tries, .. }) = statuses.get(&dest) else {
		return;
	};

	let delay = self
		.push_backoff_remaining(Some(status))
		.unwrap_or_default();

	let (deadline, retry_in) = wake_deadline(delay);

	record_push_failure(&dest, error, *tries, retry_in);
	wakes.push(Reverse((deadline, dest)));
}

#[implement(Service)]
#[inline]
pub(super) fn push_backoff_remaining(
	&self,
	status: Option<&TransactionStatus>,
) -> Option<Duration> {
	let Some(TransactionStatus::Failed { tries, last, hold }) = status else {
		return None;
	};

	let sending = &self.server.config.sending;

	exponential_backoff_remaining_held_secs(
		sending.timeout,
		sending.retry_backoff_limit,
		last.elapsed(),
		*tries,
		*hold,
	)
}

fn record_push_failure(dest: &Destination, error: &Error, tries: u32, retry_in: Duration) {
	let Destination::Push(user_id, pushkey) = dest else {
		return;
	};

	match tries {
		| PUSH_FAILURE_STREAK => error!(
			%user_id,
			%pushkey,
			streak = tries,
			retry_in_seconds = retry_in.as_secs(),
			chain = %error_chain(error),
			"Push notifications for this pusher are not being delivered",
		),
		| _ => warn!(
			%user_id,
			%pushkey,
			streak = tries,
			retry_in_seconds = retry_in.as_secs(),
			chain = %error_chain(error),
			"Push transaction failed",
		),
	}
}

/// Wake a destination holding only parked rooms when its earliest park expires.
///
/// Unlike a retry timer, it is not jittered, and it is skipped when a wake for
/// the destination is already armed to fire no later.
pub(super) fn arm_park_wake(wakes: &mut WakeQueue, dest: Destination, until: u64) {
	let deadline = park_deadline(until);

	if is_armed_by(wakes, &dest, deadline).is_false() {
		wakes.push(Reverse((deadline, dest)));
	}
}

fn park_deadline(until: u64) -> Instant {
	let now = Instant::now();
	let delay = Duration::from_secs(until.saturating_sub(now_secs()));

	deadline_in(now, delay)
}

pub(super) fn is_armed(wakes: &WakeQueue, dest: &Destination) -> bool {
	wakes
		.iter()
		.any(|Reverse((_, armed))| armed == dest)
}

fn is_armed_by(wakes: &WakeQueue, dest: &Destination, deadline: Instant) -> bool {
	wakes
		.iter()
		.any(|Reverse((due, armed))| armed == dest && *due <= deadline)
}

pub(super) fn arm_wake(wakes: &mut WakeQueue, dest: Destination, earliest_retry: SystemTime) {
	let delay = earliest_retry
		.duration_since(SystemTime::now())
		.unwrap_or_default();

	arm_wake_in(wakes, dest, delay);
}

pub(super) fn arm_wake_in(wakes: &mut WakeQueue, dest: Destination, delay: Duration) {
	let (deadline, _) = wake_deadline(delay);

	wakes.push(Reverse((deadline, dest)));
}

fn wake_deadline(delay: Duration) -> (Instant, Duration) {
	let (delay, spread) = jitter_window(delay);
	let jitter = rand_secs(0..spread);
	let now = Instant::now();
	let deadline = deadline_in(now, delay.saturating_add(jitter));
	let scheduled = deadline.saturating_duration_since(now);

	(deadline, scheduled)
}

/// Returns the current time plus the longest delay, jitter included, that
/// [`wake_deadline`] can draw for `delay`.
fn latest_deadline(delay: Duration) -> Instant {
	let (delay, spread) = jitter_window(delay);
	let jitter = Duration::from_secs(spread.saturating_sub(1));

	deadline_in(Instant::now(), delay.saturating_add(jitter))
}

/// Returns a wake's floored delay and its jitter's exclusive upper bound, in
/// whole seconds.
fn jitter_window(delay: Duration) -> (Duration, u64) {
	// Floor the delay at 1s so clock steps and past deadlines wake promptly.
	let delay = delay.max(Duration::from_secs(1));

	// Jitter by up to another delay-width (3s floor) so a backoff tier trickles back.
	(delay, delay.as_secs().max(3))
}

fn deadline_in(now: Instant, delay: Duration) -> Instant {
	now.checked_add(delay)
		.or_else(|| now.checked_add(WAKE_OVERFLOW_DELAY))
		.unwrap_or(now)
}
