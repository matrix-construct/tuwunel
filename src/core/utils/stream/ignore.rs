use futures::{Stream, StreamExt, TryStream, future::ready};

use crate::{Error, Result, utils::stream::TryExpect};

/// Selects successful or failed items from a result stream.
///
/// Success selection asserts error-free input when debug assertions are enabled
/// and filters errors when they are disabled. Error selection always discards
/// successful items, and undecodable selection keeps storage errors beside
/// them.
pub trait TryIgnore<Item>
where
	Item: Send,
	Self: Send + Sized,
{
	/// Yields successful values while conditionally ignoring errors.
	///
	/// Errors are filtered when debug assertions are disabled. When they are
	/// enabled, each item is expected to be successful so accidental error loss
	/// remains visible.
	///
	/// # Panics
	///
	/// Panics when debug assertions are enabled and the source yields an error.
	fn ignore_err(self) -> impl Stream<Item = Item> + Send;

	/// Yields successful values and storage errors, leaving out what does not
	/// decode.
	///
	/// A storage error is one [`Error::is_io`] accepts, so a caller can fail its
	/// read on it. Any other error is taken for one damaged record and dropped
	/// in every build, never a panic.
	fn ignore_undecodable(self) -> impl Stream<Item = Result<Item>> + Send;

	/// Yields errors while ignoring successful values.
	///
	/// Successful items are filtered out as the stream is polled. Errors retain
	/// their source order and value.
	fn ignore_ok(self) -> impl Stream<Item = Error> + Send;
}

impl<Item, S> TryIgnore<Item> for S
where
	S: Stream<Item = Result<Item>> + Send + TryStream + TryExpect<Item>,
	Item: Send,
	Self: Send + Sized,
{
	#[cfg(debug_assertions)]
	#[inline]
	fn ignore_err(self: S) -> impl Stream<Item = Item> + Send { self.expect_ok() }

	#[cfg(not(debug_assertions))]
	#[inline]
	fn ignore_err(self: S) -> impl Stream<Item = Item> + Send {
		self.filter_map(|res| ready(res.ok()))
	}

	#[inline]
	fn ignore_undecodable(self: S) -> impl Stream<Item = Result<Item>> + Send {
		self.filter(|res| ready(res.as_ref().err().is_none_or(Error::is_io)))
	}

	#[inline]
	fn ignore_ok(self: S) -> impl Stream<Item = Error> + Send {
		self.filter_map(|res| ready(res.err()))
	}
}
