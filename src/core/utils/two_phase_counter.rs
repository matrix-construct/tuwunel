//! Two-Phase Counter.

use std::{
	collections::VecDeque,
	ops::{Deref, Range},
	sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
	time::{Duration, Instant},
};

use crate::{Result, checked, error, is_equal_to};

/// Receives each timed permit's sequence number and how long it was held.
///
/// It runs as the permit drops, under the counter's write lock, so it must not
/// call back into the counter, and a panic in it panics the drop.
pub type HoldObserver = Box<dyn Fn(u64, Duration) + Send + Sync>; // type-erasure boundary

/// Two-Phase Counter.
///
/// This device solves the problem of a One-Phase Counter (or just a counter)
/// which is incremented to provide unique sequence numbers (or index numbers)
/// fundamental to server operation. For example, let's say a new Matrix Pdu
/// is received: the counter is incremented and its value becomes the PduId
/// used as a key for the Pdu value when writing to the database.
///
/// Problem: With a single counter shared by both writers and readers, pending
/// writes might still be in-flight and not visible to readers after the writer
/// incremented it. For example, client-sync sees the counter at a certain
/// value, but that value has no Pdu found because its write has not been
/// completed with global visibility. Client-sync will then move on to the next
/// counter value having missed the data from the current one.
pub struct Counter<F: Fn(u64) -> Result + Send + Sync> {
	/// Self is intended to be `Arc<Counter>` with inner state mutable via Lock.
	inner: RwLock<State<F>>,
}

/// Inner protected state for Two-Phase Counter.
pub struct State<F: Fn(u64) -> Result + Send + Sync> {
	/// Monotonic counter. The next sequence number is drawn by adding one to
	/// this value. That number will be persisted and added to `pending`.
	dispatched: u64,

	/// Callback to persist the next sequence number drawn from `dispatched`.
	/// This prevents pending numbers from being reused after server restart.
	commit: F,

	/// List of pending sequence numbers. One less than the minimum value in
	/// this list is the "retirement" sequence number where all writes have
	/// completed and all reads are globally visible.
	pending: VecDeque<u64>,

	/// Callback to notify updates of the retirement value. This is likely
	/// called from the destructor of a permit/guard; try not to panic.
	release: F,

	/// Receives each permit's hold at retirement; permits are timed only
	/// while one is set.
	observer: Option<HoldObserver>,
}

#[clippy::has_significant_drop]
/// Holds a dispatched sequence number until its write operation retires.
///
/// The permit dereferences to its unique sequence number and records the
/// retirement frontier sampled at dispatch. Dropping it retires the sequence
/// through the shared counter so the retirement frontier advances in order.
pub struct Permit<F: Fn(u64) -> Result + Send + Sync> {
	/// Link back to the shared-state.
	state: Arc<Counter<F>>,

	/// The retirement value computed as a courtesy when this permit was
	/// created.
	retired: u64,

	/// Sequence number of this permit.
	id: u64,

	/// When this permit was dispatched, recorded only under an observer.
	dispatched_at: Option<Instant>,
}

impl<F: Fn(u64) -> Result + Send + Sync> Counter<F> {
	/// Construct a new Two-Phase counter state. The value of `init` is
	/// considered retired, and the next sequence number dispatched will be one
	/// greater.
	pub fn new(init: u64, commit: F, release: F) -> Arc<Self> {
		Arc::new(Self {
			inner: State::new(init, commit, release).into(),
		})
	}

	/// Obtain a sequence number to conduct write operations for the scope.
	pub fn next(self: &Arc<Self>) -> Result<Permit<F>> {
		let (retired, id, dispatched_at) = self.write().dispatch()?;

		Ok(Permit::<F> {
			state: self.clone(),
			retired,
			id,
			dispatched_at,
		})
	}

	/// Raise the counter so that the next sequence number dispatched is
	/// greater than `floor`, and return the dispatched value it had before.
	///
	/// A counter already at or above `floor` is left as it is. Otherwise
	/// `floor` is committed as a dispatch commits a number, and the numbers up
	/// to it are never dispatched. Numbers still pending keep the retirement
	/// value beneath them, and once they retire it reaches `floor`.
	pub fn advance(self: &Arc<Self>, floor: u64) -> Result<u64> { self.write().advance(floor) }

	/// Report how long each permit dispatched from now on is held.
	///
	/// The observer runs under the counter's lock as each timed permit
	/// retires, with its sequence number and the time from dispatch to its
	/// drop. It replaces any observer set before; a permit timed under the old
	/// one reports to the new one when it retires.
	pub fn observe(&self, observer: HoldObserver) { self.write().observer = Some(observer); }

	/// Load the current and dispatched values simultaneously
	#[inline]
	pub fn range(&self) -> Range<u64> {
		let inner = self.read();

		Range {
			start: inner.retired(),
			end: inner.dispatched,
		}
	}

	/// Load the highest sequence number safe for reading, also known as the
	/// retirement value with writes "globally visible."
	#[inline]
	pub fn current(&self) -> u64 { self.read().retired() }

	/// Load the highest sequence number (dispatched); may still be pending or
	/// may be retired.
	#[inline]
	pub fn dispatched(&self) -> u64 { self.read().dispatched }

	/// Whether the sequence number `id` has retired.
	///
	/// Unlike [`Self::current`], an older number still pending does not hold
	/// the answer back. A number not yet dispatched has not retired.
	#[inline]
	pub fn is_retired(&self, id: u64) -> bool { self.read().is_retired(id) }

	/// Borrow the state for reading, tolerating a poisoned lock.
	///
	/// Poisoning carries no information here: `commit` runs before any mutation
	/// and `release` after all of them, so an unwind through either callback
	/// leaves the state consistent. Honoring the flag instead turns a single
	/// failed write into a permanent outage of every sequence number.
	#[inline]
	fn read(&self) -> RwLockReadGuard<'_, State<F>> {
		self.inner
			.read()
			.unwrap_or_else(PoisonError::into_inner)
	}

	/// Borrow the state for writing, tolerating a poisoned lock.
	///
	/// The reasoning is the same as [`Self::read`].
	#[inline]
	fn write(&self) -> RwLockWriteGuard<'_, State<F>> {
		self.inner
			.write()
			.unwrap_or_else(PoisonError::into_inner)
	}
}

impl<F: Fn(u64) -> Result + Send + Sync> State<F> {
	/// Create new state, starting from `init`. The next sequence number
	/// dispatched will be one greater than `init`.
	fn new(dispatched: u64, commit: F, release: F) -> Self {
		Self {
			dispatched,
			commit,
			pending: VecDeque::new(),
			release,
			observer: None,
		}
	}

	/// Dispatch the next sequence number as pending. The retired value is
	/// calculated as a courtesy while the state is under lock, and the
	/// dispatch time is taken when an observer is set.
	fn dispatch(&mut self) -> Result<(u64, u64, Option<Instant>)> {
		let prev = self.dispatched;
		let retired = self.retired();
		let dispatched = checked!(prev + 1)?;
		debug_assert!(
			!self.check_pending(dispatched),
			"sequence number cannot already be pending",
		);

		(self.commit)(dispatched)?;
		self.pending.push_back(dispatched);
		self.dispatched = dispatched;

		let dispatched_at = self.observer.as_ref().map(|_| Instant::now());

		Ok((retired, dispatched, dispatched_at))
	}

	/// Raise `dispatched` to `floor` when it is below, returning its value
	/// before.
	///
	/// The pending list stays sorted, every pending number being below
	/// `floor`. With none pending the retirement value moves to `floor` at
	/// once; otherwise the last of them to retire releases it, as
	/// [`Self::retire`] releases `dispatched`.
	fn advance(&mut self, floor: u64) -> Result<u64> {
		let prev = self.dispatched;
		if prev >= floor {
			return Ok(prev);
		}

		(self.commit)(floor)?;
		self.dispatched = floor;

		if self.pending.is_empty() {
			(self.release)(floor)
				.inspect_err(|error| error!(floor, %error, "Failed to release sequence number."))
				.ok();
		}

		Ok(prev)
	}

	/// Retire the sequence number `id`, reporting how long it was `held` when
	/// the permit was timed.
	///
	/// This runs from a destructor, so outside debug assertions a
	/// desynchronized pending list or a failing release callback is logged
	/// rather than raised as a panic.
	fn retire(&mut self, id: u64, held: Option<Duration>) {
		debug_assert!(self.check_pending(id), "sequence number must be currently pending");

		let Some(index) = self.pending_index(id) else {
			error!(id, "Sequence number was not pending for retirement.");
			return;
		};

		let removed = self.pending.remove(index);

		debug_assert_eq!(removed, Some(id), "sequence number removed must match id");

		if let Some((observe, held)) = self.observer.as_ref().zip(held) {
			observe(id, held);
		}

		// release only occurs when the oldest value retires
		if index != 0 {
			return;
		}

		// release occurs for the maximum retired value
		let release = if self.pending.is_empty() { self.dispatched } else { id };

		debug_assert!(release >= id, "sequence number released must not be less than id");

		(self.release)(release)
			.inspect_err(|error| error!(release, %error, "Failed to release sequence number."))
			.ok();
	}

	/// Calculate the retired sequence number, one less than the lowest pending
	/// sequence number. If nothing is pending the value of `dispatched` has
	/// been previously retired and is returned.
	fn retired(&self) -> u64 {
		debug_assert!(
			self.pending.iter().is_sorted(),
			"Pending values should be naturally sorted"
		);

		self.pending
			.front()
			.map(|val| val.saturating_sub(1))
			.unwrap_or(self.dispatched)
	}

	fn is_retired(&self, id: u64) -> bool {
		id <= self.retired() || (id <= self.dispatched && self.pending_index(id).is_none())
	}

	/// Get the position of `id` in the pending list.
	fn pending_index(&self, id: u64) -> Option<usize> {
		debug_assert!(
			self.pending.iter().is_sorted(),
			"Pending values should be naturally sorted"
		);

		self.pending.binary_search(&id).ok()
	}

	/// Check for `id` in the pending list sequentially (for debug and assertion
	/// purposes only)
	fn check_pending(&self, id: u64) -> bool { self.pending.iter().any(is_equal_to!(&id)) }
}

impl<F: Fn(u64) -> Result + Send + Sync> Permit<F> {
	/// Access the retired sequence number sampled at this permit's creation.
	/// This may be outdated prior to access. Obtained as a courtesy under lock.
	#[inline]
	#[must_use]
	pub fn retired(&self) -> &u64 { &self.retired }

	/// Access the sequence number obtained by this permit; a unique value
	#[inline]
	#[must_use]
	pub fn id(&self) -> &u64 { &self.id }
}

impl<F: Fn(u64) -> Result + Send + Sync> Deref for Permit<F> {
	type Target = u64;

	#[inline]
	fn deref(&self) -> &Self::Target { self.id() }
}

impl<F: Fn(u64) -> Result + Send + Sync> Drop for Permit<F> {
	fn drop(&mut self) {
		let held = self.dispatched_at.as_ref().map(Instant::elapsed);

		self.state.write().retire(self.id, held);
	}
}
