//! Compares two room states, each read on the route its handle names.
//!
//! Two states of one store compare as that store holds them. A legacy snapshot
//! and a manifold version compare by their logical keys, the only ones both
//! give.

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt, future::try_join, stream::empty};
use ruma::OwnedEventId;
use tuwunel_core::{
	Result, boxed, implement,
	itertools::Itertools,
	pair_of,
	utils::stream::{IterStream, TryIgnore, TryReadyExt, automatic_amplification},
};
use tuwunel_matrix::{TypeStateKey, room::state::resolution::StateMap};

use super::{
	Base, Route,
	state::{KeyedEntry, require_key},
};
use crate::rooms::short::ShortEventId;

type Entry = Result<KeyedEntry>;

/// Streams the entries added between two states beside their keys.
///
/// An entry is added when the second state holds it and the first does not: a
/// changed cell contributes its new event, and a removed one nothing. The read
/// is best effort: when either state cannot be read, nothing is added. A legacy
/// key whose reverse mapping fails is `None`.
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
		.try_flatten_stream()
		.ignore_err()
		.right_stream()
}

#[implement(super::Service)]
async fn added_between<'a>(
	&'a self,
	from: Base<'a>,
	to: Base<'a>,
) -> Result<impl Stream<Item = Entry> + Send> {
	let (from, to) = try_join(self.base_route(from), self.base_route(to)).await?;

	let present = |(key, shorteventid): (TypeStateKey, Option<ShortEventId>)| {
		Ok(shorteventid.map(|shorteventid| (Some(key), shorteventid)))
	};

	// The delta borrows both routes, and a late fault must leave nothing added.
	let added: Vec<_> = match (&*from, &*to) {
		| (Route::Manifold(from), Route::Manifold(to)) =>
			self.services
				.manifold
				.delta(from, to)
				.ready_try_filter_map(present)
				.try_collect()
				.await?,

		| (&Route::Legacy(from), &Route::Legacy(to)) => {
			let batches = self
				.state_added((from, to))
				.ready_chunks(automatic_amplification());

			let added = self.keyed_batches(batches).map(Ok);

			return Ok(added.left_stream());
		},

		| (from, to) => self.added_across(from, to).await?,
	};

	let added = added.into_iter().map(Ok).stream();

	Ok(added.right_stream())
}

/// Collects the entries of one state that another, on the other store, lacks.
///
/// The two stores share no short key, so both states are read whole and their
/// entries compared by logical key and event.
#[implement(super::Service)]
async fn added_across(&self, from: &Route, to: &Route) -> Result<Vec<KeyedEntry>> {
	let held: BTreeSet<_> = self.keyed_on(from).try_collect().await?;

	self.keyed_on(to)
		.ready_try_filter(|entry| !held.contains(entry))
		.try_collect()
		.await
}

/// Reports whether a state holds exactly the entries of a state map.
///
/// The entries are compared by their events' short IDs, which the map's events
/// are given when they have none. A state that names one key twice is no map's
/// equal.
///
/// # Errors
///
/// A state that fails to load, a key of it that does not resolve, or a failed
/// read of an event's short ID.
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
