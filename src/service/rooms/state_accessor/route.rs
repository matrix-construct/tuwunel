//! Routing of a state read to the store that holds its handle's state.
//!
//! A handle with a meta row names a version in the manifold's maps. Any other
//! handle is an error to a strict read, though a view's full reads and the
//! checked reads still look for its snapshot in the legacy store. A read resolves
//! its handle's route once, and passes the route on to every read it makes of
//! that handle.

use std::borrow::Cow;
#[cfg(test)]
use std::sync::atomic::Ordering;

use futures::{
	FutureExt, Stream, TryFutureExt,
	future::{ok, ready},
	stream::once,
};
use tuwunel_core::{Error, Result, err, implement};

use crate::rooms::{manifold::Version, short::ShortStateHash};

/// Where a state handle's rows are read.
///
/// The route owns what its reads need, so it can outlive the read that resolved
/// it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Route {
	/// No meta row names the handle; any snapshot of it is in the legacy store.
	Legacy(ShortStateHash),

	/// The handle's meta row resolved it to a manifold version.
	Manifold(Version),
}

/// A state handle, or the route a request already resolved for it.
///
/// A read of a bare handle resolves the handle first; a read of a route does
/// not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Base<'a> {
	/// A handle whose route the read resolves.
	Handle(ShortStateHash),

	/// A route an earlier read resolved.
	Route(&'a Route),
}

/// A handle beside its route, for a request that reads the handle more than
/// once.
///
/// Each read borrows it as its base. Without a route, as a failed resolution
/// leaves it, each read resolves the handle for itself and fails as it would
/// alone.
#[derive(Clone, Debug)]
pub struct Resolved {
	pub(super) shortstatehash: ShortStateHash,
	pub(super) route: Option<Route>,
}

impl Resolved {
	/// Reports whether the handle is known to have no version.
	///
	/// After a failed resolution it is not known, and each read tries again.
	#[inline]
	pub(super) fn is_missing(&self) -> bool { matches!(self.route, Some(Route::Legacy(_))) }
}

impl From<ShortStateHash> for Base<'_> {
	#[inline]
	fn from(shortstatehash: ShortStateHash) -> Self { Self::Handle(shortstatehash) }
}

impl<'a> From<&'a Route> for Base<'a> {
	#[inline]
	fn from(route: &'a Route) -> Self { Self::Route(route) }
}

impl<'a> From<&'a Resolved> for Base<'a> {
	#[inline]
	fn from(Resolved { shortstatehash, route }: &'a Resolved) -> Self {
		route
			.as_ref()
			.map_or(Self::Handle(*shortstatehash), Self::Route)
	}
}

impl From<ShortStateHash> for Resolved {
	#[inline]
	fn from(shortstatehash: ShortStateHash) -> Self { Self { shortstatehash, route: None } }
}

/// Resolves a handle once for a request that reads it more than once.
///
/// After a failed resolution each read retries it, and handles its own error.
#[implement(super::Service)]
pub async fn resolve(&self, shortstatehash: ShortStateHash) -> Resolved {
	let route = self.route(shortstatehash).map(Result::ok).await;

	Resolved { shortstatehash, route }
}

/// Resolves a state handle's route.
///
/// One point get, served by the block cache; a request that reads one handle
/// more than once resolves it once and passes the route down.
///
/// # Errors
///
/// A failed read, or a meta row that does not decode: neither is taken for the
/// legacy route.
#[implement(super::Service)]
pub async fn route(&self, shortstatehash: ShortStateHash) -> Result<Route> {
	#[cfg(test)]
	self.routes.fetch_add(1, Ordering::Relaxed);

	self.services
		.manifold
		.resolve(shortstatehash)
		.map_ok(|version| version.map_or(Route::Legacy(shortstatehash), Route::Manifold))
		.await
}

/// Streams the error of [`missing`], once.
///
/// A strict read that ended empty instead would pass a lost state off as one
/// without entries.
pub(super) fn missing_entries<T>(
	shortstatehash: ShortStateHash,
) -> impl Stream<Item = Result<T>> + Send
where
	T: Send,
{
	once(ready(Err(missing(shortstatehash))))
}

/// The error a strict read returns for a state handle without a version.
///
/// It is a database error, which `optional()` and `present()` do not take for an
/// absent cell. A best-effort read still answers its default over one.
pub(super) fn missing(shortstatehash: ShortStateHash) -> Error {
	err!(Database("Missing state IDs: state {shortstatehash} has no version."))
}

/// Returns a base's route, resolving a bare handle.
///
/// A route the caller resolved stays borrowed, and one resolved here is the
/// caller's to own.
#[implement(super::Service)]
pub(super) async fn base_route<'a>(&self, base: Base<'a>) -> Result<Cow<'a, Route>> {
	match base {
		| Base::Route(route) => Ok(Cow::Borrowed(route)),
		| Base::Handle(shortstatehash) =>
			self.route(shortstatehash)
				.map_ok(Cow::Owned)
				.await,
	}
}

/// Streams a base's read on its route, resolving a bare handle first.
///
/// A failed resolution is the stream's one error. The stream holds neither the
/// base's borrow nor the route once `read` has it, so `read` takes from the route
/// what it needs.
#[implement(super::Service)]
pub(super) fn routed<'a, Read, Items, T>(
	&'a self,
	base: Base<'_>,
	read: Read,
) -> impl Stream<Item = Result<T>> + Send + use<'a, Read, Items, T>
where
	Read: FnOnce(&Route) -> Items + Send + 'a,
	Items: Stream<Item = Result<T>> + Send + 'a,
	T: Send + 'a,
{
	// Joined streams exceed the type-length limit if both branches name `Items`.
	let route = match base {
		| Base::Route(route) => ok(route.clone()).left_future(),
		| Base::Handle(shortstatehash) => self.route(shortstatehash).right_future(),
	};

	route
		.map_ok(move |route| read(&route))
		.try_flatten_stream()
}

/// Runs a read, and returns how many handles it resolved beside its output.
///
/// The count covers every resolution of the service while the read runs, so a
/// test runs no other read beside it.
#[cfg(test)]
#[implement(super::Service)]
pub(crate) async fn resolutions<Read>(&self, read: Read) -> (usize, Read::Output)
where
	Read: Future + Send,
{
	let before = self.routes.load(Ordering::Relaxed);
	let output = read.await;
	let after = self.routes.load(Ordering::Relaxed);

	(after.saturating_sub(before), output)
}
