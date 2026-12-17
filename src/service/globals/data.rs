//! Persistent global counter and database version state.
//!
//! The counter records sequence numbers before handing them to writers and tracks their ordered
//! retirement through permits. The same map stores the database schema version used by migrations.

use std::{ops::Range, sync::Arc};

use futures::TryFutureExt;
use tokio::sync::watch::Sender;
use tuwunel_core::{
	Result, err, implement,
	utils::{
		result::NotFound,
		two_phase_counter::{Counter as TwoPhaseCounter, HoldObserver, Permit as TwoPhasePermit},
		u64_from_bytes,
	},
};
use tuwunel_database::{Database, Deserialized, Handle, Map, Txn};

/// Owns persistent global state and the two-phase sequence counter.
///
/// Dispatched counter values are recorded before use. A watch channel publishes the retirement
/// frontier as outstanding permits are dropped.
pub struct Data {
	global: Arc<Map>,
	retires: Sender<u64>,
	counter: Arc<Counter>,
	/// Database handle used to report process-wide read-only state.
	pub(super) db: Arc<Database>,
}

/// Permit guarding one dispatched global sequence number.
///
/// The permit exposes the allocated number and retires it on drop. Retirement advances in dispatch
/// order even when later permits finish first.
pub type Permit = TwoPhasePermit<Callback>;
type Counter = TwoPhaseCounter<Callback>;
type Callback = Box<dyn Fn(u64) -> Result + Send + Sync>;

const COUNTER: &[u8] = b"c";

impl Data {
	/// Restores the global counter and initializes retirement notifications.
	///
	/// A fresh database starts at zero, making one the first dispatched sequence number.
	///
	/// # Panics
	///
	/// Panics when the stored counter cannot be read or decoded.
	pub(super) fn new(args: &crate::Args<'_>) -> Self {
		let db = args.db.clone();
		let global = args.db["global"].clone();
		let count =
			Self::stored_count(global.get_blocking(COUNTER)).expect("initialize global counter");

		let retires = Sender::new(count);

		Self {
			db: args.db.clone(),
			global,
			retires: retires.clone(),
			counter: Counter::new(
				count,
				Box::new(move |count| Self::store_count(&db, &db["global"], count)),
				Box::new(move |count| Self::handle_retire(&retires, count)),
			),
		}
	}

	/// Waits for all sequence numbers dispatched at call time to retire.
	///
	/// The dispatched frontier is sampled before subscribing. The returned frontier is guaranteed
	/// to be at least that sample.
	#[inline]
	pub(super) async fn wait_pending(&self) -> Result<u64> {
		let count = self.counter.dispatched();
		self.wait_count(&count).await.inspect(|retired| {
			debug_assert!(
				*retired >= count,
				"Expecting retired sequence number >= snapshotted dispatch number"
			);
		})
	}

	/// Waits until the retirement frontier reaches `count`.
	///
	/// The returned frontier may exceed `count` when additional permits retire before the waiter is
	/// notified.
	#[inline]
	pub(super) async fn wait_count(&self, count: &u64) -> Result<u64> {
		self.retires
			.subscribe()
			.wait_for(|retired| retired.ge(count))
			.map_ok(|retired| *retired)
			.map_err(|e| err!(debug_error!("counter channel error {e:?}")))
			.await
	}

	/// Dispatches the next sequence number and returns its retirement permit.
	///
	/// Dispatch records the new number before exposing it to the caller.
	///
	/// # Panics
	///
	/// Panics when the counter is exhausted or the dispatched value cannot be recorded.
	#[inline]
	pub(super) fn next_count(&self) -> Permit {
		self.counter
			.next()
			.expect("failed to obtain next sequence number")
	}

	/// Returns the highest fully retired sequence number.
	///
	/// All writes through this frontier are safe for readers to observe.
	#[inline]
	pub(super) fn current_count(&self) -> u64 { self.counter.current() }

	/// Raises the counter to `floor` when it is below, recording the new value
	/// as a dispatch records it, and returns the dispatched value before.
	#[inline]
	pub(super) fn advance_count(&self, floor: u64) -> Result<u64> { self.counter.advance(floor) }

	#[inline]
	pub(super) fn count_retired(&self, count: u64) -> bool { self.counter.is_retired(count) }

	/// Returns the retired-to-dispatched counter range.
	///
	/// The start is the reader-visible frontier and the end is the latest dispatched value.
	#[inline]
	pub(super) fn pending_count(&self) -> Range<u64> { self.counter.range() }

	#[inline]
	pub(super) fn observe_count_holds(&self, observer: HoldObserver) {
		self.counter.observe(observer);
	}

	#[tracing::instrument(name = "retire", level = "debug", skip(sender))]
	fn handle_retire(sender: &Sender<u64>, count: u64) -> Result {
		let _prev = sender.send_replace(count);

		Ok(())
	}

	#[tracing::instrument(name = "dispatch", level = "debug", skip(db, global))]
	fn store_count(db: &Arc<Database>, global: &Arc<Map>, count: u64) -> Result {
		let _cork = db.cork();
		global.insert(COUNTER, count.to_be_bytes());

		Ok(())
	}
}

/// Decodes the counter read at startup, where only an absent record reads as zero.
///
/// Any other read error, and a stored value that is not eight bytes, returns an error rather
/// than restarting the counter over numbers existing records already hold.
#[implement(Data)]
fn stored_count(read: Result<Handle<'_>>) -> Result<u64> {
	read.present()?
		.as_deref()
		.map_or(Ok(0_u64), u64_from_bytes)
}

impl Data {
	/// Stores a new database schema version.
	///
	/// The value replaces the existing version in the global metadata map.
	pub fn bump_database_version(&self, new_version: u64) {
		self.global.raw_put(b"version", new_version);
	}

	/// Loads the current database schema version.
	///
	/// Missing or undecodable values are treated as version zero.
	pub async fn database_version(&self) -> u64 {
		self.database_version_record()
			.await
			.deserialized()
			.unwrap_or(0)
	}
}

/// Reads the stored schema version without decoding it.
///
/// A caller telling a missing or undecodable record from version zero takes this
/// over [`Self::database_version`]. A missing record is a not-found error.
#[implement(Data)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn database_version_record(&self) -> Result<Handle<'_>> {
	self.global.get(b"version").await
}

/// Stages a new database schema version into a write, as
/// [`Self::bump_database_version`] stores it.
///
/// The version changes when the caller's write executes, together with
/// everything else it holds.
#[implement(Data)]
#[must_use]
pub fn stage_database_version(&self, mut txn: Txn, new_version: u64) -> Txn {
	txn.raw_put(&self.global, b"version", new_version);
	txn
}

#[cfg(test)]
mod tests {
	use std::io::{Error as IoError, ErrorKind as IoErrorKind};

	use tuwunel_core::{Err, Result};
	use tuwunel_database::Handle;

	use super::Data;

	#[test]
	fn only_an_absent_counter_reads_as_zero() {
		let absent = Err!(Request(NotFound("counter")));
		let unreadable = read_error(IoErrorKind::NotFound);
		let corrupt = read_error(IoErrorKind::InvalidData);

		assert!(matches!(Data::stored_count(absent), Ok(0)));
		assert!(matches!(Data::stored_count(unreadable), Err(error) if error.is_not_found()));
		assert!(matches!(Data::stored_count(corrupt), Err(error) if !error.is_not_found()));
	}

	fn read_error(kind: IoErrorKind) -> Result<Handle<'static>> {
		Err(IoError::from(kind).into())
	}
}
