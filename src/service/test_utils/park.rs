//! Stops a read at a named point while a test commits around it.
//!
//! Each read that reaches the point passes through a [`Park`], and waits there only
//! while a test holds it.

#[cfg(test)]
mod tests;

use std::time::Duration;

use tokio::{
	sync::{Mutex, MutexGuard, watch::Sender},
	time::timeout,
};
use tuwunel_core::implement;

const WAIT: Duration = Duration::from_secs(10);

/// A point where a read waits while a test holds it.
///
/// It counts the reads stopped there now, never those that have gone on. A read
/// still waiting when the next hold begins is stopped by that one too.
#[derive(Debug, Default)]
pub(crate) struct Park {
	gate: Mutex<()>,
	stopped: Sender<usize>,
}

/// A read counted at the park, until it goes on.
///
/// A read dropped while it waits is counted no longer either.
struct Stopped<'a>(&'a Sender<usize>);

/// Passes a read on, or stops it while a test holds the park.
///
/// A read is counted before it waits, and no longer once it has the gate, so a
/// later holder never counts one that has gone on.
#[implement(Park)]
pub(crate) async fn park(&self) {
	let stopped = Stopped::new(&self.stopped);
	let gate = self.gate.lock().await;

	drop(stopped);
	drop(gate);
}

/// Holds the park, so every read that reaches it waits until the guard drops.
///
/// Reads already past the park go on.
#[implement(Park)]
pub(crate) async fn hold(&self) -> MutexGuard<'_, ()> { self.gate.lock().await }

/// Waits until a read is stopped at the park.
///
/// It returns at once when one already is. The caller holds the park.
///
/// # Panics
///
/// When none stops within [`WAIT`].
#[implement(Park)]
pub(crate) async fn reached(&self) {
	let mut stopped = self.stopped.subscribe(); // wait_for takes &mut self
	let reached = stopped.wait_for(|stopped| *stopped > 0);

	timeout(WAIT, reached)
		.await
		.expect("a read reaches the park in time")
		.expect("the park outlives the wait");
}

impl<'a> Stopped<'a> {
	fn new(stopped: &'a Sender<usize>) -> Self {
		stopped.send_modify(|stopped| *stopped = stopped.saturating_add(1));

		Self(stopped)
	}
}

impl Drop for Stopped<'_> {
	fn drop(&mut self) {
		self.0
			.send_modify(|stopped| *stopped = stopped.saturating_sub(1));
	}
}
