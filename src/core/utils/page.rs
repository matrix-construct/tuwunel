//! One page cut out of a sequence held in full.
//!
//! The length of the sequence is known, so a page that ends exactly at its end
//! names no next one.

/// Cuts one page of at most `limit` items, starting at the offset `from`.
///
/// The second value is the offset of the next page, absent once this page
/// reaches the end of `items`. A `limit` of zero names `from` again, so a
/// caller that loops on it makes no progress.
pub fn page<Items>(
	items: Items,
	from: usize,
	limit: usize,
) -> (impl Iterator<Item = Items::Item>, Option<usize>)
where
	Items: IntoIterator<IntoIter: ExactSizeIterator>,
{
	let items = items.into_iter();
	let total = items.len();
	let end = total
		.saturating_sub(from)
		.min(limit)
		.saturating_add(from);

	let next = end.lt(&total).then_some(end);

	(items.skip(from).take(limit), next)
}
