use std::{fmt::Debug, sync::Arc};

use futures::{FutureExt, TryFutureExt, future::ready};
use rocksdb::{DBPinnableSlice, ReadOptions, WriteBatchWithIndex};
use tokio::task::consume_budget;
use tuwunel_core::{Err, Result, err, implement, utils::result::MapExpect};

use crate::{
	Handle,
	util::{is_incomplete, map_err, or_else},
};

/// The outcome of a point read at the block-cache tier.
///
/// A value answers the read, and an error is a confirmed absence or a failure;
/// `Ok(None)` is a miss, which still needs a read from storage.
pub(crate) type CachedRead<'a> = Result<Option<Handle<'a>>>;

/// Fetches a raw key asynchronously and returns a pinned value handle.
///
/// Cache results consume cooperative scheduler budget, while misses run on the
/// engine's blocking pool. The returned handle keeps its RocksDB value storage
/// pinned for the handle's lifetime.
#[implement(super::Map)]
#[tracing::instrument(skip(self, key), fields(%self), level = "trace")]
pub fn get<K>(
	self: &Arc<Self>,
	key: &K,
) -> impl Future<Output = Result<Handle<'_>>> + Send + use<'_, K>
where
	K: AsRef<[u8]> + Debug + ?Sized,
{
	let cached = self.get_cached(key);

	self.complete_get(cached, key)
}

/// Completes a point read from the result of its cache-tier attempt.
///
/// A found value, an absence or a failure answers after consuming cooperative
/// scheduler budget, while a miss (`Ok(None)`) reads the key on the engine's
/// blocking pool.
#[implement(super::Map)]
#[inline]
pub(crate) fn complete_get<'a, K>(
	self: &'a Arc<Self>,
	cached: CachedRead<'a>,
	key: &K,
) -> impl Future<Output = Result<Handle<'a>>> + Send + use<'a, K>
where
	K: AsRef<[u8]> + ?Sized,
{
	use crate::pool::Get;

	if matches!(cached, Err(_) | Ok(Some(_))) {
		return consume_budget()
			.map(move |()| cached.map_expect("data found in cache"))
			.left_future();
	}

	debug_assert!(matches!(cached, Ok(None)), "expected status Incomplete");
	let cmd = Get {
		map: self.clone(),
		key: [key.as_ref().into()].into(),
		res: None,
	};

	self.engine
		.pool
		.execute_get(cmd)
		.and_then(|mut res| ready(res.remove(0)))
		.right_future()
}

/// Fetches a raw key from block cache without storage I/O.
///
/// A cache miss returns `Ok(None)`, while a cached absence or database failure
/// remains an error.
#[implement(super::Map)]
#[tracing::instrument(skip(self, key), name = "cache", level = "trace")]
pub(crate) fn get_cached<K>(&self, key: &K) -> CachedRead<'_>
where
	K: AsRef<[u8]> + Debug + ?Sized,
{
	let res = self.get_blocking_opts(key, &self.cache_read_options);
	cached_handle_from(res)
}

/// Fetches a raw key from an indexed write batch, else from block cache.
///
/// The batch's last operation on the key answers without reading the database:
/// a put with a copy of its value, a delete as not found. A key the batch lacks
/// is read from block cache as `get_cached` reads it, a miss being `Ok(None)`.
#[implement(super::Map)]
#[tracing::instrument(skip(self, batch, key), name = "indexed", level = "trace")]
pub(crate) fn get_cached_indexed<K>(&self, batch: &WriteBatchWithIndex, key: &K) -> CachedRead<'_>
where
	K: AsRef<[u8]> + ?Sized,
{
	let res = batch.get_pinned_from_batch_and_db_cf(
		&self.engine.db,
		&self.cf(),
		key,
		&self.cache_read_options,
	);

	cached_handle_from(res)
}

/// Fetches a raw key synchronously and returns a pinned value handle.
///
/// The call may block on storage and populate RocksDB caches. The returned
/// handle keeps its value storage pinned for the handle's lifetime.
#[implement(super::Map)]
#[tracing::instrument(skip(self, key), name = "blocking", level = "trace")]
pub fn get_blocking<K>(&self, key: &K) -> Result<Handle<'_>>
where
	K: AsRef<[u8]> + ?Sized,
{
	let res = self.get_blocking_opts(key, &self.read_options);
	handle_from(res)
}

/// Performs a pinned point read with explicit RocksDB read options.
///
/// The raw RocksDB result distinguishes absence from storage failure for the
/// caller to classify.
#[implement(super::Map)]
fn get_blocking_opts<K>(
	&self,
	key: &K,
	read_options: &ReadOptions,
) -> Result<Option<DBPinnableSlice<'_>>, rocksdb::Error>
where
	K: AsRef<[u8]> + ?Sized,
{
	self.engine
		.db
		.get_pinned_cf_opt(&self.cf(), key, read_options)
}

/// Converts a RocksDB point-read result into a required value handle.
///
/// Missing values become the database not-found error, while RocksDB failures
/// use the shared error mapping.
#[inline]
pub(super) fn handle_from(
	result: Result<Option<DBPinnableSlice<'_>>, rocksdb::Error>,
) -> Result<Handle<'_>> {
	result
		.map_err(map_err)?
		.map(Handle::from)
		.ok_or(err!(Request(NotFound("Not found in database"))))
}

/// Classifies a block-cache point-read result.
///
/// `Ok(None)` represents a cache miss, a cached absence becomes not-found, and
/// other RocksDB failures use the shared error mapping.
#[inline]
pub(super) fn cached_handle_from(
	result: Result<Option<DBPinnableSlice<'_>>, rocksdb::Error>,
) -> CachedRead<'_> {
	match result {
		// cache hit; not found
		| Ok(None) => Err!(Request(NotFound("Not found in database"))),

		// cache hit; value found
		| Ok(Some(result)) => Ok(Some(Handle::from(result))),

		// cache miss; unknown
		| Err(error) if is_incomplete(&error) => Ok(None),

		// some other error occurred
		| Err(error) => or_else(error),
	}
}
