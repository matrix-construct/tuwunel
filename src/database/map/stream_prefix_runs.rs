use std::{fmt::Debug, sync::Arc};

use futures::Stream;
use rocksdb::Direction;
use tuwunel_core::{Result, implement};

use super::seek::seek_stream_with;
use crate::{KeyBuf, keyval::KeyVal, stream::Runs};

/// Streams the rows each run under a raw prefix holds at one or two target
/// positions.
///
/// A run is the keys under the prefix that share everything before a separator
/// and an eight-byte complemented big-endian position, so its rows sort newest
/// first. `targets` descend, are equal for a one-version read, and `u64::MAX`
/// asks for the newest row. Each run yields its newest row at or below each
/// target, so up to two distinct rows, or none when neither target finds one;
/// the caller tells two apart by the key's position. The prefix should end with
/// a separator, so a key extending its last field is not read as one of its
/// runs, and no run's key may begin another's, as holds when every key under
/// the prefix has the same fields and no field holds a separator.
///
/// The scan steps at most [`RESEEK_AFTER`](crate::RESEEK_AFTER) rows inside a
/// run and then reseeks the same iterator, so the stream reads one implicit
/// snapshot for its whole life. Only the initial seek may go to the blocking
/// pool; a reseek runs inline on the polling task.
///
/// `project` runs on the borrowed row, and its error is that run's item. A key
/// the scan lands on that is no run's row is an error item the scan steps over,
/// though rows a reseek passes are never inspected. An empty value is yielded
/// like any row, and an iterator error is yielded once and ends the stream.
#[implement(super::Map)]
pub fn raw_stream_prefix_runs<'a, P, F, T>(
	self: &'a Arc<Self>,
	prefix: &P,
	targets: [u64; 2],
	project: F,
) -> impl Stream<Item = Result<T>> + Send + use<'a, P, F, T>
where
	P: AsRef<[u8]> + ?Sized + Debug,
	F: for<'k> Fn(KeyVal<'k>) -> Result<T> + Send + 'a,
	T: Send + 'a,
{
	let prefix = prefix.as_ref();
	let owned_prefix = KeyBuf::from_slice(prefix);

	// The pooled arm builds the cursor after this call returns, so it owns its copy.
	seek_stream_with(self, Direction::Forward, Some(prefix), None, move |state| {
		Runs::new(state, owned_prefix, targets, project)
	})
}
