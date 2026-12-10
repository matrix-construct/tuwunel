use std::cmp::Ordering::{self, Greater, Less};

use futures::Stream;

use super::union_sorted_stream2_by;
use crate::utils::ReadyExt;

// `None` marks the key absent.
type Entry<K, V, E> = Result<(K, Option<V>), E>;

/// Lays one ascending stream of keyed entries over another, the top entry
/// winning an equal key.
///
/// Both streams ascend under `cmp` by key. A top entry with no value hides its
/// key, and any entry with no value is dropped. An error at either head is
/// yielded before a keyed entry, the base's first when both heads are errors.
pub fn overlay_sorted_stream2_by<K, V, E, Base, Top, F>(
	base: Base,
	top: Top,
	cmp: F,
) -> impl Stream<Item = Result<(K, V), E>> + Send
where
	Base: Stream<Item = Entry<K, V, E>> + Send,
	Top: Stream<Item = Entry<K, V, E>> + Send,
	F: Fn(&K, &K) -> Ordering + Send,
	K: Send,
	V: Send,
	E: Send,
{
	let by_key = move |a: &Entry<K, V, E>, b: &Entry<K, V, E>| match (a, b) {
		| (Ok((a, _)), Ok((b, _))) => cmp(a, b),
		| (Err(_), _) => Less,
		| (Ok(_), Err(_)) => Greater,
	};

	union_sorted_stream2_by(base, top, by_key).ready_filter_map(|entry| {
		entry
			.map(|(key, value)| value.map(|value| (key, value)))
			.transpose()
	})
}
