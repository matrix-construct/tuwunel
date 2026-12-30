//! Routing of a state read to the store that holds its handle's state.
//!
//! A handle with a meta row names a version in the manifold's maps, and any
//! other handle a snapshot in the legacy store. A read resolves its handle's
//! route once, and passes the route on to every read it makes of that handle.

use std::borrow::Cow;
#[cfg(test)]
use std::sync::atomic::Ordering;

use futures::TryFutureExt;
use tuwunel_core::{Result, implement};

use crate::rooms::{manifold::Version, short::ShortStateHash};

/// Where a state handle's rows are read.
///
/// The route owns what its reads need, so it can outlive the read that resolved
/// it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Route {
	/// No meta row names the handle; its snapshot is in the legacy store.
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

impl From<ShortStateHash> for Base<'_> {
	#[inline]
	fn from(shortstatehash: ShortStateHash) -> Self { Self::Handle(shortstatehash) }
}

impl<'a> From<&'a Route> for Base<'a> {
	#[inline]
	fn from(route: &'a Route) -> Self { Self::Route(route) }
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
