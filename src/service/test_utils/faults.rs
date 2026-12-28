//! Reads a test fails on demand.
//!
//! A service holds a [`Fault`] for each read a test can fail, and passes that
//! read's result through it at the read. The service's own handling of the
//! result after it is what the test exercises.

use std::{
	io::Error as IoError,
	sync::atomic::{AtomicBool, Ordering},
};

use futures::{
	Stream, StreamExt,
	future::{
		Either::{Left, Right},
		ready,
	},
	stream::once,
};
use tuwunel_core::{Error, Result, err, implement, utils::BoolExt};

/// A read a test makes fail.
///
/// It passes the read's results through until the test calls `fail`, and again
/// once it calls `recover`.
#[derive(Debug, Default)]
pub(crate) struct Fault(AtomicBool);

/// Fails the read from now on.
///
/// Every later read through this fault fails until the test lets it recover.
#[implement(Fault)]
pub(crate) fn fail(&self) { self.0.store(true, Ordering::Relaxed); }

/// Lets the read succeed again.
///
/// Later reads pass their own results through, as before the test called
/// `fail`.
#[implement(Fault)]
pub(crate) fn recover(&self) { self.0.store(false, Ordering::Relaxed); }

/// Returns the read's result, or an error once the test has failed the read.
///
/// The error replaces whatever the read returned, an error of its own
/// included.
#[implement(Fault)]
pub(crate) fn read<T>(&self, result: Result<T>) -> Result<T> { self.read_or(result, failure) }

/// Returns the read's result, or a transient I/O error once the test has failed
/// the read.
///
/// The error is one a retry may clear, unlike the damage that `read` reports.
#[implement(Fault)]
pub(crate) fn read_io<T>(&self, result: Result<T>) -> Result<T> {
	self.read_or(result, || Err(IoError::other("the test interrupted the read").into()))
}

#[implement(Fault)]
fn read_or<T>(&self, result: Result<T>, failure: impl FnOnce() -> Result<T>) -> Result<T> {
	self.failed()
		.is_false()
		.then_some(result)
		.unwrap_or_else(failure)
}

/// Passes a scan's items, or once the test has failed the read, its first item
/// and then an error.
///
/// A failed scan forwards at most one of its items, then yields the error.
#[implement(Fault)]
pub(crate) fn scan<Items, T>(
	&self,
	items: Items,
) -> impl Stream<Item = Result<T>> + Send + use<Items, T>
where
	Items: Stream<Item = Result<T>> + Send,
	T: Send,
{
	if self.failed().is_false() {
		Right(items)
	} else {
		Left(items.take(1).chain(once(ready(failure()))))
	}
}

#[implement(Fault)]
#[inline]
fn failed(&self) -> bool { self.0.load(Ordering::Relaxed) }

fn failure<T>() -> Result<T> { Err(failed_read()) }

/// The error a failed read returns.
///
/// Reads and scans fail with the same database error, which a test compares
/// against.
pub(crate) fn failed_read() -> Error { err!(Database("the test failed the read")) }
