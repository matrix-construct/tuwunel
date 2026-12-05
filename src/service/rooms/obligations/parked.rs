//! Parks records whose runs failed, and retries them with a growing wait.
//!
//! A failed run moves its record out of its lane into the parked map, so the
//! lane goes on past it. The worker's tick retries the parked records that are
//! due, a bounded number at a time. The first retry is due a minute after the
//! failure, and each failure since doubles the wait, up to six hours. When a
//! record is due is stored with it, so a restart keeps every wait.

use std::sync::atomic::Ordering;

use futures::{StreamExt, TryStreamExt};
use tokio::task::consume_budget;
use tuwunel_core::{
	Error, Result, error, implement,
	utils::{IterStream, time::now_millis},
	warn,
};
use tuwunel_database::{Map, Txn};

use super::{
	Effect, Service,
	key::{Key, decode, lane, park, unpark},
	runner::Held,
};

/// A tick retries at most this many parked records.
///
/// It bounds the work one sweep adds beside the drains, however many records
/// fail at once; the rest wait for later ticks.
pub(super) const RETRIES: usize = 64;

/// A parked record waits this long for its first retry, in milliseconds.
///
/// A minute, so a transient failure clears at the next tick or the one after.
const FIRST_WAIT_MS: u64 = 60_000;

/// A parked record never waits longer than this between retries, in
/// milliseconds.
///
/// Six hours, so a record failing for good is still tried a few times a day,
/// each try logged.
const MAX_WAIT_MS: u64 = 21_600_000;

/// Parks a record whose run failed, or puts off a parked record's next retry.
///
/// The run's locks are still held, so a purge or a teardown, which takes the
/// record under the same lock, either took it first and the run found nothing,
/// or waits and takes the parked row. The record's own value moves with it; a
/// record parked from its lane overwrites one parked before under its key.
///
/// The batch is an ordinary commit, without the flush a run's success takes: a
/// crash before the write-ahead log's next flush undoes it whole, so the record
/// is held where it was before the failure and runs again, at startup or at its
/// earlier time.
#[implement(Service)]
pub(super) fn park(&self, held: Held, key: &[u8], value: &[u8], error: &Error) {
	let (attempts, value) = match held {
		| Held::Outstanding => (0, value),
		| Held::Parked => {
			let (_, attempts, value) = unpark(value);

			(attempts, value)
		},
	};

	let attempts = attempts.saturating_add(1);
	let due = now_millis().saturating_add(delay(attempts));
	let (lane, pdu_id) = decode(key);

	warn!(?lane, ?pdu_id, attempts, due, %error, "Running an obligation failed.");

	self.parking(self.records(held), key, &park(due, attempts, value))
		.execute();

	self.counters
		.parked
		.fetch_add(1, Ordering::Relaxed);

	#[cfg(test)]
	self.hooks.parked_record();
}

/// Returns how long a record waits after its `attempts`th failure, in
/// milliseconds.
///
/// A minute after the first, doubled for each failure since, at most six hours.
pub(super) fn delay(attempts: u32) -> u64 {
	2_u64
		.checked_pow(attempts.saturating_sub(1))
		.and_then(|factor| FIRST_WAIT_MS.checked_mul(factor))
		.unwrap_or(MAX_WAIT_MS)
		.min(MAX_WAIT_MS)
}

/// Builds a park: the record's delete from where it was held, then its parked
/// row, one batch.
///
/// The put follows the delete, so a parked record's row stays, rewritten.
#[implement(Service)]
fn parking(&self, records: &Map, key: &[u8], parked: &[u8]) -> Txn {
	let mut txn = self.services.db.txn();

	txn.del_raw(records, key);
	txn.insert_raw(&self.db.roomeffectpdu_parked, key, parked);
	txn
}

/// Tells whether a record is due to run: an outstanding one always, a parked
/// one once its time has come.
///
/// A sweep finds its due keys before taking their locks, so a parked row
/// rewritten meanwhile, by its lane's own failure, waits for its new time.
pub(super) fn due(held: Held, value: &[u8]) -> bool {
	match held {
		| Held::Outstanding => true,
		| Held::Parked => unpark(value).0 <= now_millis(),
	}
}

/// Retries the parked records now due, at most [`RETRIES`] of them, one at a
/// time.
///
/// Their keys are read first, so no cursor stays open across a retry, and the
/// read offers to yield to the drains beside it at every row it passes, due or
/// not. A failed read is logged and ends the sweep; the next tick sweeps again.
/// Rows of a tag this build does not know are passed over, as are rows whose
/// effect is not [`ready`](Service::ready), so a backlog waiting on one takes
/// none of the sweep's places.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn retry_parked(&self) {
	let now = now_millis();
	let ready = |effect| self.ready(effect);
	let keys: Result<Vec<Key>> = self
		.db
		.roomeffectpdu_parked
		.raw_stream()
		.map_ok(|row| due_key(row, now, ready))
		.boxed() // Send generality
		.filter_map(yielding)
		.take(RETRIES)
		.try_collect()
		.await;

	let Ok(keys) = keys.inspect_err(|error| error!(%error, "Reading parked obligations failed."))
	else {
		return;
	};

	keys.iter()
		.stream()
		.for_each(|key| self.retry(key))
		.await;
}

/// Offers to yield to the drains beside the sweep, then passes a row on.
///
/// A named function, not an async closure: the capture-free closure's
/// obligation failed incremental rebuilds (an `evaluate_obligation` ICE).
async fn yielding(row: Result<Option<Key>>) -> Option<Result<Key>> {
	consume_budget().await;
	row.transpose()
}

/// Returns a parked row's key when this build knows its tag, its effect is
/// `ready` and the row is due by `now`.
///
/// Only a due row's key is copied out of the cursor, owned, so it outlives the
/// cursor's advance while the sweep gathers the rest.
fn due_key<Ready>((key, parked): (&[u8], &[u8]), now: u64, ready: Ready) -> Option<Key>
where
	Ready: Fn(Effect) -> bool,
{
	let due = lane(key).effect().is_some_and(ready) && unpark(parked).0 <= now;

	due.then(|| key.iter().copied().collect())
}

/// Retries one parked record by a run's own steps, against its parked key.
///
/// A failed read before the run's locks leaves the record due, so the next
/// tick retries it.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn retry(&self, key: &[u8]) {
	self.counters
		.retried
		.fetch_add(1, Ordering::Relaxed);

	let (lane, pdu_id) = decode(key);
	let Some(effect) = self.runnable(lane, &pdu_id) else {
		return;
	};

	self.try_run(Held::Parked, effect, &pdu_id, key)
		.await
		.map(drop)
		.unwrap_or_else(
			|error| error!(?lane, ?pdu_id, %error, "Reading a parked obligation failed."),
		);
}
