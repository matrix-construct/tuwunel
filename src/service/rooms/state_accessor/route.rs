//! Resolution of a state read's handle to the version it names.
//!
//! A handle with a meta row names a version in the manifold's maps, and any other
//! handle is an error to a strict read. A read resolves its handle once, and
//! passes the version on to every read it makes of that handle.

use std::borrow::Cow;
#[cfg(test)]
use std::sync::atomic::Ordering;

use futures::{FutureExt, Stream, TryFutureExt, future::ok};
use tuwunel_core::{Error, Result, err, implement};

use crate::rooms::{manifold::Version, short::ShortStateHash};

/// A state handle, or the version a request already resolved it to.
///
/// A read of a bare handle resolves the handle first; a read of a version does
/// not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Base<'a> {
	/// A handle the read resolves.
	Handle(ShortStateHash),

	/// A version an earlier read resolved.
	Version(&'a Version),
}

/// A handle beside its version, for a request that reads the handle more than
/// once.
///
/// Each read borrows it as its base. If the resolution fails or finds no version,
/// each read tries again for itself and handles its own error.
#[derive(Clone, Debug)]
pub struct Resolved {
	pub(super) shortstatehash: ShortStateHash,
	pub(super) version: Option<Version>,
}

impl From<ShortStateHash> for Base<'_> {
	#[inline]
	fn from(shortstatehash: ShortStateHash) -> Self { Self::Handle(shortstatehash) }
}

impl<'a> From<&'a Version> for Base<'a> {
	#[inline]
	fn from(version: &'a Version) -> Self { Self::Version(version) }
}

impl<'a> From<&'a Resolved> for Base<'a> {
	#[inline]
	fn from(Resolved { shortstatehash, version }: &'a Resolved) -> Self {
		version
			.as_ref()
			.map_or(Self::Handle(*shortstatehash), Self::Version)
	}
}

impl From<ShortStateHash> for Resolved {
	#[inline]
	fn from(shortstatehash: ShortStateHash) -> Self { Self { shortstatehash, version: None } }
}

/// Resolves a handle once for a request that reads it more than once.
///
/// When that gives no version, each read tries again and handles its own error.
#[implement(super::Service)]
pub async fn resolve(&self, shortstatehash: ShortStateHash) -> Resolved {
	let version = self.route(shortstatehash).map(Result::ok).await;

	Resolved { shortstatehash, version }
}

/// Resolves a handle as [`Self::resolve`] does, `None` when it has no version.
///
/// A failed resolution does not count as that. It leaves the handle without its
/// version, for each read to retry.
#[implement(super::Service)]
pub(super) async fn resolve_versioned(&self, shortstatehash: ShortStateHash) -> Option<Resolved> {
	match self.lookup(shortstatehash).await {
		| Ok(None) => None,
		| Ok(version) => Some(Resolved { shortstatehash, version }),
		| Err(_) => Some(shortstatehash.into()),
	}
}

/// Resolves a state handle to its version.
///
/// One point get, served by the block cache; a request that reads one handle
/// more than once resolves it once and passes the version down.
///
/// # Errors
///
/// A handle without a version, a failed read, or a meta row that does not decode.
#[implement(super::Service)]
pub async fn route(&self, shortstatehash: ShortStateHash) -> Result<Version> {
	self.lookup(shortstatehash)
		.await?
		.ok_or_else(|| missing(shortstatehash))
}

#[implement(super::Service)]
fn lookup(
	&self,
	shortstatehash: ShortStateHash,
) -> impl Future<Output = Result<Option<Version>>> + Send + '_ {
	#[cfg(test)]
	self.routes.fetch_add(1, Ordering::Relaxed);

	self.services.manifold.resolve(shortstatehash)
}

/// The error a strict read returns for a state handle without a version.
///
/// It is a database error, which `optional()` and `present()` do not take for an
/// absent cell. A best-effort read still answers its default over one.
fn missing(shortstatehash: ShortStateHash) -> Error {
	err!(Database("Missing state IDs: state {shortstatehash} has no version."))
}

/// Returns a base's version, resolving a bare handle.
///
/// A version the caller resolved stays borrowed, and one resolved here is the
/// caller's to own.
#[implement(super::Service)]
pub(super) async fn base_route<'a>(&self, base: Base<'a>) -> Result<Cow<'a, Version>> {
	match base {
		| Base::Version(version) => Ok(Cow::Borrowed(version)),
		| Base::Handle(shortstatehash) =>
			self.route(shortstatehash)
				.map_ok(Cow::Owned)
				.await,
	}
}

/// Streams a base's read at its version, resolving a bare handle first.
///
/// A failed resolution is the stream's one error. The stream holds neither the
/// base's borrow nor the version once `read` has it, so `read` takes from the
/// version what it needs.
#[implement(super::Service)]
pub(super) fn routed<'a, Read, Items, T>(
	&'a self,
	base: Base<'_>,
	read: Read,
) -> impl Stream<Item = Result<T>> + Send + use<'a, Read, Items, T>
where
	Read: FnOnce(&Version) -> Items + Send + 'a,
	Items: Stream<Item = Result<T>> + Send + 'a,
	T: Send + 'a,
{
	// Joined streams exceed the type-length limit if both branches name `Items`.
	let version = match base {
		| Base::Version(version) => ok(version.clone()).left_future(),
		| Base::Handle(shortstatehash) => self.route(shortstatehash).right_future(),
	};

	version
		.map_ok(move |version| read(&version))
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
