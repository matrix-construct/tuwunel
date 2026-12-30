//! Compares two room states, each read on the route its handle names.
//!
//! Two states of one store compare as that store holds them. A legacy snapshot
//! and a manifold version compare by their logical keys, the only ones both
//! give.

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use futures::{
	Stream, StreamExt, TryFutureExt, TryStreamExt,
	future::{ready, try_join},
	stream::{empty, once},
};
use tuwunel_core::{
	Result, boxed, implement,
	itertools::Itertools,
	pair_of,
	utils::stream::{IterStream, ReadyExt, TryIgnore, TryReadyExt, automatic_amplification},
};
use tuwunel_matrix::TypeStateKey;

use super::{Base, Route, state::KeyedEntry};
use crate::rooms::{
	manifold::{Version, key::encoded_cmp},
	short::ShortEventId,
	state_compressor::{CompressedState, ShortStateInfo, parse_compressed_state_event},
};

type Entry = Result<KeyedEntry>;

/// Streams the entries added between two states beside their keys.
///
/// An entry is added when the second state holds it and the first does not: a
/// changed cell contributes its new event, and a removed one nothing. The read
/// is best effort, as [`Self::state_added`] is: when either state cannot be read,
/// nothing is added. A legacy key whose reverse mapping fails is `None`.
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

/// Reports whether a state holds exactly the entries of a compressed one.
///
/// A legacy snapshot is compared as it is stored. A manifold version is
/// compared by logical key, and a compressed entry whose key does not resolve
/// answers no.
///
/// # Errors
///
/// A failed resolution or read, or a manifold row that does not decode. A
/// version is read up to its first difference, so a fault past it is not met.
#[implement(super::Service)]
pub(crate) async fn state_equals<'a, Handle>(
	&self,
	base: Handle,
	state: &CompressedState,
) -> Result<bool>
where
	Handle: Into<Base<'a>> + Send,
{
	let equals = |layers: Vec<ShortStateInfo>| {
		layers
			.last()
			.is_some_and(|current| *current.full_state == *state)
	};

	match &*self.base_route(base.into()).await? {
		| Route::Manifold(version) => self.version_equals(version, state).await,
		| &Route::Legacy(shortstatehash) =>
			self.services
				.state_compressor
				.load_shortstatehash_info(shortstatehash)
				.map_ok(equals)
				.await,
	}
}

#[implement(super::Service)]
// a whole room's comparison, kept off the debug-build worker stack of the receive path
#[boxed(debug)]
async fn version_equals(&self, version: &Version, state: &CompressedState) -> Result<bool> {
	let batches = state
		.iter()
		.copied()
		.map(parse_compressed_state_event)
		.stream()
		.ready_chunks(automatic_amplification());

	let keyed: Vec<_> = self
		.keyed_batches(batches)
		.ready_filter_map(|(key, shorteventid)| Some((key?, shorteventid)))
		.collect()
		.await;

	if keyed.len() != state.len() {
		return Ok(false);
	}

	// The trailing `None` tells a proper prefix, on either side, from an equal state.
	let entries = keyed
		.into_iter()
		.sorted_unstable_by(|(a, _), (b, _)| encoded_cmp(a, b))
		.map(Some)
		.chain([None])
		.stream();

	self.services
		.manifold
		.version_full(version)
		.map_ok(Some)
		.chain(once(ready(Ok(None))))
		.zip(entries)
		.map(|(cell, entry)| cell.map(|cell| cell == entry))
		.try_all(ready)
		.await
}
