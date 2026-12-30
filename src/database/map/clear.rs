use std::sync::Arc;

use futures::{Stream, TryStreamExt};
use tuwunel_core::{Result, error, implement, utils::stream::TryReadyExt};

use crate::keyval::Key;

/// Deletes a cache's entries as [`Map::clear`] does, logging a scan that fails.
///
/// The entries left can be rebuilt or read again, so a caller clearing several
/// caches goes on to the next.
///
/// # Panics
///
/// Panics if RocksDB rejects a deletion or an uncorked flush fails.
///
/// [`Map::clear`]: super::Map::clear
#[implement(super::Map)]
#[tracing::instrument(level = "trace")]
pub async fn clear_logged(self: &Arc<Self>) {
	self.clear()
		.await
		.inspect_err(|error| error!(map = self.name(), %error, "Cache not cleared."))
		.ok();
}

/// Deletes all entries that exist when the clear scan begins.
///
/// The operation scans a consistent iterator view, so later writes can remain.
///
/// # Errors
///
/// Returns the error that ended the scan. The entries before it are already
/// removed, and the rest remain.
///
/// # Panics
///
/// Panics if RocksDB rejects a deletion or an uncorked flush fails.
#[implement(super::Map)]
#[tracing::instrument(level = "trace")]
pub async fn clear(self: &Arc<Self>) -> Result {
	self.for_clear()
		.ready_try_for_each(|_| Ok(()))
		.await
}

/// Deletes each entry visible to a clear scan and yields its key.
///
/// The iterator view is fixed when the stream begins, so later writes can
/// remain. Polling drives deletion and exposes scan errors to the caller. Each
/// yielded key borrows cursor storage and must not be retained across another
/// poll.
///
/// # Panics
///
/// Panics if RocksDB rejects a deletion or an uncorked flush fails.
#[implement(super::Map)]
#[tracing::instrument(level = "trace")]
pub fn for_clear(self: &Arc<Self>) -> impl Stream<Item = Result<Key<'_>>> + Send {
	self.raw_keys().inspect_ok(|key| self.remove(key))
}
