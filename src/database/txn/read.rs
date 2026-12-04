//! Reads through a transaction's queued operations.
//!
//! Each read finds its queued operations on the caller before it returns, and
//! reads the rest from the database through the map's ordinary path. A point
//! read seeks an indexed batch and scans a plain one; a prefix read scans
//! either. The future or stream it returns captures bytes borrowed from or
//! copied out of the batch, never the transaction itself, and the borrow keeps
//! the transaction from being written while it lives: a caller writing from
//! what it read copies what it needs and ends the read first. The database side
//! is not isolated, so a write another writer commits shows through.

use std::{
	cmp::Ordering::{self, Greater, Less},
	convert::identity,
	fmt::Debug,
	sync::Arc,
};

use futures::{Stream, StreamExt, TryStreamExt, future::ok};
use serde::{Deserialize, Serialize};
use tuwunel_core::{
	Err, Result, implement,
	itertools::Itertools,
	utils::{IterStream, ReadyExt, set::union_sorted_stream2_by},
};

use super::{Batch, Record, Txn};
use crate::{
	Handle, Map,
	keyval::{
		Key, KeyVal, Slice, Val, result_deserialize, result_deserialize_key, serialize_key,
	},
	map::CachedRead,
};

// The last queued operation on a key: a put's value, or `None` for a delete.
type Staged<'a, V = Val<'a>> = (Key<'a>, Option<V>);

/// Fetches a serialized key through the transaction's queued operations.
///
/// The key is encoded with the database serializer, and queued operations take
/// precedence as in [`Txn::get`].
///
/// # Panics
///
/// Panics if the key cannot be serialized, `map` belongs to another database,
/// or the batch representation is malformed.
#[implement(Txn)]
pub fn qry<'a, K>(
	&'a self,
	map: &'a Arc<Map>,
	key: &K,
) -> impl Future<Output = Result<Handle<'a>>> + Send + use<'a, K>
where
	K: Serialize + ?Sized + Debug,
{
	let key = serialize_key(key).expect("failed to serialize query key");

	self.get(map, &key)
}

/// Fetches a raw key through the transaction's queued operations.
///
/// The last operation queued on the key answers: a put with its value, an
/// empty one included, and a delete as not found, like an absent row. A plain
/// batch finds it by scanning, an indexed one by seeking. A key with nothing
/// queued is read as [`Map::get`] reads it, so another writer's commit before
/// that read shows through.
///
/// # Panics
///
/// Panics if `map` belongs to another database or the batch representation is
/// malformed.
#[implement(Txn)]
#[tracing::instrument(skip(self, map, key), fields(%map), level = "trace")]
pub fn get<'a, K>(
	&'a self,
	map: &'a Arc<Map>,
	key: &K,
) -> impl Future<Output = Result<Handle<'a>>> + Send + use<'a, K>
where
	K: AsRef<Slice> + Debug + ?Sized,
{
	self.assert_map(map);
	self.read.set(true);

	let key = key.as_ref();
	let cached = match &self.batch {
		| Batch::Plain(_) => self.get_scanned(map, key),
		| Batch::Indexed(batch) => map.get_cached_indexed(batch, key),
	};

	map.complete_get(cached, key)
}

/// Finds the last operation queued on a key by scanning the batch.
///
/// A key with nothing queued is read from block cache, a miss being `Ok(None)`
/// for the pool to answer.
#[implement(Txn)]
fn get_scanned<'a>(&'a self, map: &'a Map, key: &Slice) -> CachedRead<'a> {
	let cf_id = map.cf_id();
	let staged = self
		.records()
		.filter(|record| record.cf_id == cf_id && record.key == key)
		.last();

	match staged {
		| None => map.get_cached(key),
		| Some(Record { val: Some(val), .. }) => Ok(Some(Handle::from(val))),
		| Some(Record { val: None, .. }) => Err!(Request(NotFound("Not found in database"))),
	}
}

/// Streams deserialized keys matching a serialized prefix, in ascending order.
///
/// Queued operations take precedence as in [`Txn::raw_keys_prefix`]. Any
/// borrowed key must not be retained across another poll.
///
/// # Panics
///
/// Panics if the prefix cannot be serialized, `map` belongs to another
/// database, or the batch representation is malformed.
#[implement(Txn)]
pub fn keys_prefix<'a, K, P>(
	&'a self,
	map: &'a Arc<Map>,
	prefix: &P,
) -> impl Stream<Item = Result<Key<'a, K>>> + Send + use<'a, K, P>
where
	P: Serialize + ?Sized + Debug,
	K: Deserialize<'a> + Send,
{
	let prefix = serialize_key(prefix).expect("failed to serialize query key");
	let staged = self.staged_prefix(map, &prefix, |val| val.and(Some(())));
	let base = map
		.raw_keys_from(&prefix)
		.try_take_while(move |key: &Key<'_>| ok(key.starts_with(&prefix)))
		.map_ok(|key| (key, Some(())));

	overlay(base, staged)
		.map_ok(|(key, ())| key)
		.map(result_deserialize_key)
}

/// Streams raw keys matching a raw prefix, in ascending order.
///
/// Keys queued under the prefix join the database's, and a queued delete
/// hides one; the database side is read as [`Map::raw_keys_prefix`] reads it.
/// Yielded keys must not be retained across another poll.
///
/// # Panics
///
/// Panics if `map` belongs to another database or the batch representation is
/// malformed.
#[implement(Txn)]
pub fn raw_keys_prefix<'a, P>(
	&'a self,
	map: &'a Arc<Map>,
	prefix: &'a P,
) -> impl Stream<Item = Result<Key<'a>>> + Send + 'a
where
	P: AsRef<Slice> + ?Sized + Debug + Sync + 'a,
{
	let staged = self.staged_prefix(map, prefix.as_ref(), |val| val.and(Some(())));
	let base = map
		.raw_keys_prefix(prefix)
		.map_ok(|key| (key, Some(())));

	overlay(base, staged).map_ok(|(key, ())| key)
}

/// Streams deserialized entries matching a serialized prefix, in ascending
/// order.
///
/// Queued operations take precedence as in [`Txn::raw_stream_prefix`]. Any
/// borrowed key or value must not be retained across another poll.
///
/// # Panics
///
/// Panics if the prefix cannot be serialized, `map` belongs to another
/// database, or the batch representation is malformed.
#[implement(Txn)]
pub fn stream_prefix<'a, K, V, P>(
	&'a self,
	map: &'a Arc<Map>,
	prefix: &P,
) -> impl Stream<Item = Result<KeyVal<'a, K, V>>> + Send + use<'a, K, V, P>
where
	P: Serialize + ?Sized + Debug,
	K: Deserialize<'a> + Send,
	V: Deserialize<'a> + Send,
{
	let prefix = serialize_key(prefix).expect("failed to serialize query key");
	let staged = self.staged_prefix(map, &prefix, identity);
	let base = map
		.raw_stream_from(&prefix)
		.try_take_while(move |(key, _): &KeyVal<'_>| ok(key.starts_with(&prefix)))
		.map_ok(|(key, val)| (key, Some(val)));

	overlay(base, staged).map(result_deserialize)
}

/// Streams raw entries matching a raw prefix, in ascending order.
///
/// A put queued under the prefix replaces the database's entry or joins the
/// stream, and a queued delete hides one. The database side is read as
/// [`Map::raw_stream_prefix`] reads it, as of the cursor's seek, so another
/// writer's commit before the seek shows through. Yielded keys and values must
/// not be retained across another poll.
///
/// # Panics
///
/// Panics if `map` belongs to another database or the batch representation is
/// malformed.
#[implement(Txn)]
pub fn raw_stream_prefix<'a, P>(
	&'a self,
	map: &'a Arc<Map>,
	prefix: &'a P,
) -> impl Stream<Item = Result<KeyVal<'a>>> + Send + 'a
where
	P: AsRef<Slice> + ?Sized + Debug + Sync + 'a,
{
	let staged = self.staged_prefix(map, prefix.as_ref(), identity);
	let base = map
		.raw_stream_prefix(prefix)
		.map_ok(|(key, val)| (key, Some(val)));

	overlay(base, staged)
}

/// Collects the last operation queued on each key of `map` under `prefix`.
///
/// One scan of the batch yields the keys in ascending order, each value
/// projected through `project` before the keys are sorted.
#[implement(Txn)]
fn staged_prefix<'a, V, F>(
	&'a self,
	map: &Map,
	prefix: &Slice,
	project: F,
) -> impl Iterator<Item = Staged<'a, V>> + Send + use<'a, V, F>
where
	F: Fn(Option<Val<'a>>) -> Option<V>,
	V: Send,
{
	self.assert_map(map);

	let cf_id = map.cf_id();

	self.records()
		.filter(|record| record.cf_id == cf_id && record.key.starts_with(prefix))
		.map(|Record { key, val, .. }| (key, project(val)))
		.enumerate()
		.sorted_unstable_by(|(i, (a, _)), (j, (b, _))| a.cmp(b).then(j.cmp(i)))
		.dedup_by(|(_, (a, _)), (_, (b, _))| a == b)
		.map(|(_, staged)| staged)
}

/// Merges queued operations over the database's entries, in key order.
///
/// A queued put replaces an equal database key or joins the stream, a queued
/// delete hides one, and a database error passes at once.
fn overlay<'a, V, S, I>(
	base: S,
	staged: I,
) -> impl Stream<Item = Result<(Key<'a>, V)>> + Send + 'a
where
	S: Stream<Item = Result<Staged<'a, V>>> + Send + 'a,
	I: Iterator<Item = Staged<'a, V>> + Send + 'a,
	V: Send + 'a,
{
	let staged = staged.map(Ok).stream();

	union_sorted_stream2_by(base, staged, by_key).ready_filter_map(|entry| {
		entry
			.map(|(key, val)| val.map(|val| (key, val)))
			.transpose()
	})
}

fn by_key<V>(a: &Result<Staged<'_, V>>, b: &Result<Staged<'_, V>>) -> Ordering {
	match (a, b) {
		| (Ok((a, _)), Ok((b, _))) => a.cmp(b),
		| (Err(_), _) => Less,
		| (Ok(_), Err(_)) => Greater,
	}
}
