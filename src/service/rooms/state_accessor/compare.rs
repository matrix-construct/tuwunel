//! Compares two room states by their logical keys, each read on its handle's
//! route.
//!
//! Both need a version. The comparison with a state map fails without one, and
//! the best-effort additions are then empty.

#[cfg(test)]
mod tests;

use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt, future::try_join, stream::empty};
use ruma::OwnedEventId;
use tuwunel_core::{
	Result, boxed, implement,
	itertools::Itertools,
	pair_of,
	utils::stream::{IterStream, TryIgnore, TryReadyExt},
};
use tuwunel_matrix::room::state::resolution::StateMap;

use super::{
	Base, Route,
	route::missing,
	state::{KeyedEntry, require_key},
};

/// Streams the entries added between two states beside their keys.
///
/// An entry is added when the second state holds it and the first does not: a
/// changed cell contributes its new event, and a removed one nothing. The read
/// is best effort: when either state cannot be read, nothing is added.
///
/// Equal bases are not read. A handle never equals a route resolved from it, so
/// a caller that resolved one side of an unchanged pair passes that route as
/// both.
#[implement(super::Service)]
pub fn state_added_keyed<'a, Handle>(
	&'a self,
	(from, to): pair_of!(Handle),
) -> impl Stream<Item = KeyedEntry> + Send + 'a
where
	Handle: Into<Base<'a>>,
{
	let (from, to) = (from.into(), to.into());

	if from == to {
		return empty().left_stream();
	}

	self.added_between(from, to)
		.map_ok(IterStream::try_stream)
		.try_flatten_stream()
		.ignore_err()
		.right_stream()
}

/// Reads the entries one state adds to another.
///
/// Every read is done before the iterator is returned, so a late fault leaves
/// nothing added.
#[implement(super::Service)]
async fn added_between(
	&self,
	from: Base<'_>,
	to: Base<'_>,
) -> Result<impl Iterator<Item = KeyedEntry> + Send + use<>> {
	let (from, to) = try_join(self.base_route(from), self.base_route(to)).await?;
	let cells = match (&*from, &*to) {
		| (Route::Manifold(from), Route::Manifold(to)) =>
			self.services
				.manifold
				.delta_cells(from, to)
				.await?,

		| (Route::Legacy(shortstatehash), _) | (_, Route::Legacy(shortstatehash)) =>
			return Err(missing(*shortstatehash)),
	};

	let added = cells.filter_map(|(key, shorteventid)| Some((Some(key), shorteventid?)));

	Ok(added)
}

/// Reports whether a state holds exactly the entries of a state map.
///
/// The entries are compared by their events' short IDs, which the map's events
/// are given when they have none.
///
/// # Errors
///
/// A state that fails to load, or a failed read of an event's short ID.
#[implement(super::Service)]
// a whole room's comparison, kept off the debug-build worker stack of the receive path
#[boxed(debug)]
pub(crate) async fn state_equals<'a, Handle>(
	&'a self,
	base: Handle,
	state: &StateMap<OwnedEventId>,
) -> Result<bool>
where
	Handle: Into<Base<'a>> + Send,
{
	let entries: Vec<_> = self
		.state_full_keyed(base)
		.ready_and_then(require_key)
		.try_collect()
		.await?;

	if entries.len() != state.len() {
		return Ok(false);
	}

	let state = self
		.services
		.short
		.get_or_create_short_state(state)
		.await?;

	// As many on either side, so the pairs leave nothing out.
	let equal = entries
		.into_iter()
		.sorted_unstable()
		.zip(state)
		.all(|((key, held), (state_key, named))| key.eq(state_key) && held == named);

	Ok(equal)
}
