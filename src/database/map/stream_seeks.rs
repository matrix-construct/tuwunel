use std::sync::Arc;

use futures::{Stream, StreamExt, stream::empty};
use rocksdb::Direction;
use tuwunel_core::{Result, implement, utils::split_first};

use super::seek::seek_stream_with;
use crate::{KeyBuf, keyval::KeyVal, stream::Seeks};

/// Answers each of an ascending sequence of raw keys with its run's newest row
/// at or below the key's position.
///
/// Each key is a run's key, a separator and an eight-byte complemented
/// big-endian position, as [`raw_stream_prefix_runs`](super::Map::raw_stream_prefix_runs)
/// reads them, and no run's key may begin another's. The stream yields one
/// item per key, in order: `Some` with the projected row, `None` when the run
/// holds no such row or the map ends first, or an error when the row found
/// shares the run's bytes at another length and so is no run's row. The keys
/// must ascend; keys out of order are answered wrongly, unchecked.
///
/// One forward iterator serves every key: the read steps at most
/// [`RESEEK_AFTER`](crate::RESEEK_AFTER) rows toward a key and then reseeks to
/// it, so the stream reads one implicit snapshot for its whole life. Only the
/// initial seek may go to the blocking pool; a reseek runs inline on the
/// polling task. `project` runs on the borrowed row, and its error is that
/// key's item; an iterator error is yielded once and ends the stream.
#[implement(super::Map)]
pub fn raw_stream_seeks<'a, I, K, F, T>(
	self: &'a Arc<Self>,
	keys: I,
	project: F,
) -> impl Stream<Item = Result<Option<T>>> + Send
where
	I: Iterator<Item = K> + Send + 'a,
	K: AsRef<[u8]>,
	F: for<'k> Fn(KeyVal<'k>) -> Result<T> + Send + 'a,
	T: Send + 'a,
{
	let Some((first, keys)) = split_first(keys) else {
		return empty().left_stream();
	};

	let first = first.as_ref();
	let owned_first = KeyBuf::from_slice(first);

	// The pooled arm builds the cursor after this call returns, so it owns its copy.
	seek_stream_with(self, Direction::Forward, Some(first), None, move |state| {
		Seeks::new(state, owned_first, keys, project)
	})
	.right_stream()
}
