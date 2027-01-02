//! Atomic database writes backed by one RocksDB write batch.
//!
//! A transaction queues operations for maps owned by one database engine and
//! commits them only when [`Txn::execute`] consumes it. Typed operations use
//! the database codec, while raw operations preserve caller-provided bytes.
//! Its reads see the operations it has queued, merged over the database, and a
//! transaction whose point reads meet a large batch indexes it for them.

mod batch;
mod read;

use std::{
	cell::Cell,
	error::Error as StdError,
	fmt::{self, Debug, Display},
	iter::once,
	sync::Arc,
};

use rocksdb::{WriteBatch, WriteOptions};
use serde::Serialize;
use tuwunel_core::{Error, Result, error, implement, utils::BoolExt};

use self::batch::Batch;
use crate::{
	Engine, Map,
	keyval::{Key, Slice, Val, serialize_key, serialize_val},
	util::or_else,
};

/// Atomic write batch spanning one or more column families from one database.
///
/// Every queued map must belong to the captured engine because column family
/// identifiers are interpreted within that database. Dropping an unexecuted
/// transaction leaves the database unchanged. Its batch is plain unless it was
/// created indexed or until point reads justify an index ([`Txn::index`]).
/// RocksDB's indexed batch must not be read from two threads at once, and the
/// read flag is a `Cell`, so a transaction is `Send` and not `Sync`.
#[must_use = "does nothing until execute()"]
pub struct Txn {
	batch: Batch,
	engine: Arc<Engine>,

	/// Set by a point read, so the next staging may index a large batch.
	read: Cell<bool>,
}

/// Failure stage of a fallible transaction commit.
///
/// A sync failure follows an accepted atomic write, so callers must reconcile
/// the stored bytes before advancing dependent work.
#[derive(Debug)]
pub enum TxnError {
	/// The engine rejected the batch write.
	Write(Error),

	/// The batch was accepted but the WAL durability barrier failed.
	Sync(Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Record<'a> {
	pub(crate) cf_id: u32,
	pub(crate) key: Key<'a>,

	/// The value of a put, or `None` for a delete.
	pub(crate) val: Option<Val<'a>>,
}

struct Records<'a> {
	data: Key<'a>,
}

/// Batch representation header: a fixed64 sequence then a fixed32 count.
const HEADER: usize = 12;

/// Worst-case per-record overhead: a type tag and three varint32s.
const PER_OP: usize = 16;

/// Operations a batch holds, after a point read, before its next staging
/// indexes it.
///
/// Measured with 55-byte keys and 8-byte values over four maps: at 64
/// operations a point read costs about 525 ns scanned against 230 indexed, or
/// 765 ns against 300 for a key the batch lacks, while staging costs 60 ns an
/// operation plain against 207 indexed and promotion 12 microseconds. Below
/// about 32 the scan keeps pace; from 64 one read saves what two stagings add.
pub(crate) const INDEX_THRESHOLD: usize = 64;

/// Record tags per rocksdb `write_batch.cc`; puts and deletes against
/// column family id 0 encode as the legacy untagged types.
#[derive(Clone, Copy)]
enum Tag {
	Deletion = 0x0,
	Value = 0x1,
	CfDeletion = 0x4,
	CfValue = 0x5,
}

impl TryFrom<u8> for Tag {
	type Error = u8;

	fn try_from(byte: u8) -> Result<Self, Self::Error> {
		match byte {
			| 0x0 => Ok(Self::Deletion),
			| 0x1 => Ok(Self::Value),
			| 0x4 => Ok(Self::CfDeletion),
			| 0x5 => Ok(Self::CfValue),
			| unrecognized => Err(unrecognized),
		}
	}
}

impl Display for TxnError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			| Self::Write(error) => write!(f, "transaction write failed: {error}"),
			| Self::Sync(error) => write!(f, "transaction written but WAL sync failed: {error}"),
		}
	}
}

impl StdError for TxnError {}

impl From<TxnError> for Error {
	fn from(error: TxnError) -> Self { Self::Std(error.into()) }
}

/// Creates an empty transaction for one database engine.
///
/// Operations can be appended through the typed or raw queueing methods. The
/// transaction remains inert until [`Txn::execute`] consumes it.
#[implement(Txn)]
pub fn new(engine: &Arc<Engine>) -> Self {
	Self {
		batch: Batch::Plain(WriteBatch::default()),
		engine: engine.clone(),
		read: Cell::new(false),
	}
}

/// Creates an empty transaction with reserved batch capacity.
///
/// `capacity_bytes` reserves storage for the serialized RocksDB batch
/// representation. The reservation affects allocation only and does not queue
/// an operation.
#[implement(Txn)]
pub fn with_capacity_bytes(engine: &Arc<Engine>, capacity_bytes: usize) -> Self {
	Self {
		batch: Batch::Plain(WriteBatch::with_capacity_bytes(capacity_bytes)),
		engine: engine.clone(),
		read: Cell::new(false),
	}
}

/// Creates an empty transaction whose batch is indexed from the start.
///
/// Its point reads seek the index rather than scanning the queued operations,
/// for a transaction that will queue many and read through them. Unlike a
/// promoted batch, it accepts maps outside the engine's startup catalog.
#[implement(Txn)]
pub fn indexed(engine: &Arc<Engine>) -> Self {
	Self {
		batch: Batch::indexed(0),
		engine: engine.clone(),
		read: Cell::new(false),
	}
}

/// Queues raw key and value pairs for one map from a single pass.
///
/// The database codec is not applied, and the write batch copies each supplied
/// byte sequence. Empty input produces an empty transaction whose execution is
/// a no-op.
#[implement(Txn)]
pub fn insert<I, K, V>(map: &Map, items: I) -> Self
where
	I: IntoIterator<Item = (K, V)>,
	K: AsRef<Slice>,
	V: AsRef<Slice>,
{
	items
		.into_iter()
		.fold(Self::new(map.engine()), |mut txn, (key, val)| {
			txn.insert_raw(map, key, val);
			txn
		})
}

/// Queues raw deletions of keys from one map from a single pass.
///
/// The database codec is not applied, and removing a key the map does not hold
/// succeeds. Empty input produces an empty transaction whose execution is a
/// no-op.
#[implement(Txn)]
pub fn remove<I, K>(map: &Map, keys: I) -> Self
where
	I: IntoIterator<Item = K>,
	K: AsRef<Slice>,
{
	keys.into_iter()
		.fold(Self::new(map.engine()), |mut txn, key| {
			txn.del_raw(map, key);
			txn
		})
}

/// Queues a raw slice for one map with a precomputed capacity estimate.
///
/// The estimate includes payload lengths and worst-case record overhead before
/// the items are copied into the write batch. Empty input produces an empty
/// transaction.
#[implement(Txn)]
pub fn insert_slice<K, V>(map: &Map, items: &[(K, V)]) -> Self
where
	K: AsRef<Slice>,
	V: AsRef<Slice>,
{
	let capacity_bytes = size_hint(items.iter().map(|(key, val)| (key, val)));

	items.iter().fold(
		Self::with_capacity_bytes(map.engine(), capacity_bytes),
		|mut txn, (key, val)| {
			txn.insert_raw(map, key, val);
			txn
		},
	)
}

/// Queues raw entries across maps from a nonempty single pass.
///
/// The first item selects the database engine, and every subsequent map must
/// belong to that same engine. The database codec is not applied to keys or
/// values.
///
/// # Panics
///
/// Panics when `items` is empty or when any map belongs to a different database
/// engine.
#[implement(Txn)]
pub fn insert_each<'a, I, K, V>(items: I) -> Self
where
	I: IntoIterator<Item = (&'a Map, K, V)>,
	K: AsRef<Slice>,
	V: AsRef<Slice>,
{
	let mut items = items.into_iter();
	let (map, key, val) = items
		.next()
		.expect("insert_each: at least one item");

	let mut txn = Self::new(map.engine());

	txn.insert_raw(map, key, val);
	txn.extend(items);

	txn
}

/// Queues a nonempty raw slice across maps with a capacity estimate.
///
/// The first item selects the database engine, and every map must belong to
/// that same engine. The database codec is not applied to keys or values.
///
/// # Panics
///
/// Panics when `items` is empty or when any map belongs to a different database
/// engine.
#[implement(Txn)]
pub fn insert_each_slice<K, V>(items: &[(&Map, K, V)]) -> Self
where
	K: AsRef<[u8]>,
	V: AsRef<[u8]>,
{
	let map = items
		.first()
		.expect("insert_each_slice: at least one item")
		.0;

	let capacity_bytes = size_hint(items.iter().map(|(_, key, val)| (key, val)));

	let mut txn = Self::with_capacity_bytes(map.engine(), capacity_bytes);

	txn.extend(
		items
			.iter()
			.map(|(map, key, val)| (*map, key, val)),
	);

	txn
}

/// Serializes and queues entries across maps from a nonempty pass.
///
/// The first item selects the database engine, and every map must belong to
/// that same engine. All keys and values are encoded with the database record
/// codec before being copied into the batch.
///
/// # Panics
///
/// Panics when `items` is empty, a map belongs to another database engine, or
/// serialization of a key or value fails.
#[implement(Txn)]
pub fn put_each<'a, I, K, V>(items: I) -> Self
where
	I: IntoIterator<Item = (&'a Map, K, V)>,
	K: Serialize + Debug,
	V: Serialize,
{
	let mut items = items.into_iter();
	let (map, key, val) = items.next().expect("put_each: at least one item");
	let txn = Self::new(map.engine());

	once((map, key, val))
		.chain(items)
		.fold(txn, |mut txn, (map, key, val)| {
			txn.put(map, key, val);
			txn
		})
}

/// Serializes and queues one insertion.
///
/// The key and value use the database record codec, and the operation remains
/// pending until [`Txn::execute`]. The map must belong to the transaction's
/// database engine.
///
/// # Panics
///
/// Panics when the map belongs to another database engine or serialization of
/// the key or value fails.
#[implement(Txn)]
pub fn put<K, V>(&mut self, map: &Map, key: K, val: V)
where
	K: Serialize + Debug,
	V: Serialize,
{
	let key = serialize_key(key).expect("failed to serialize batch key");
	let val = serialize_val(val).expect("failed to serialize batch val");

	self.staging(map).put_cf(&map.cf(), key, val);
}

/// Serializes the key and queues one raw-value insertion.
///
/// The key uses the database record codec, while the value bytes are copied
/// unchanged into the batch. The operation remains pending until
/// [`Txn::execute`], and the map must belong to the transaction's database
/// engine.
///
/// # Panics
///
/// Panics when the map belongs to another database engine or serialization of
/// the key fails.
#[implement(Txn)]
pub fn put_raw<K, V>(&mut self, map: &Map, key: K, val: V)
where
	K: Serialize + Debug,
	V: AsRef<Slice>,
{
	let key = serialize_key(key).expect("failed to serialize batch key");

	self.staging(map).put_cf(&map.cf(), key, val);
}

/// Queues one raw-key insertion after serializing the value.
///
/// The key bytes are copied unchanged into the batch, while the value uses the
/// database record codec. The operation remains pending until [`Txn::execute`],
/// and the map must belong to the transaction's database engine.
///
/// # Panics
///
/// Panics when the map belongs to another database engine or serialization of
/// the value fails.
#[implement(Txn)]
pub fn raw_put<K, V>(&mut self, map: &Map, key: K, val: V)
where
	K: AsRef<Slice>,
	V: Serialize,
{
	let val = serialize_val(val).expect("failed to serialize batch val");

	self.staging(map).put_cf(&map.cf(), key, val);
}

/// Serializes and queues one deletion.
///
/// The key uses the database record codec, and the operation remains pending
/// until [`Txn::execute`]. The map must belong to the transaction's database
/// engine.
///
/// # Panics
///
/// Panics when the map belongs to another database engine or serialization of
/// the key fails.
#[implement(Txn)]
pub fn del<K>(&mut self, map: &Map, key: K)
where
	K: Serialize + Debug,
{
	let key = serialize_key(key).expect("failed to serialize batch key");

	self.staging(map).delete_cf(&map.cf(), key);
}

/// Queues one deletion for an already serialized key.
///
/// The key bytes are copied into the write batch without invoking the database
/// codec. The map must belong to the transaction's database engine.
///
/// # Panics
///
/// Panics when the map belongs to another database engine.
#[implement(Txn)]
pub fn del_raw<K>(&mut self, map: &Map, key: K)
where
	K: AsRef<Slice>,
{
	self.staging(map).delete_cf(&map.cf(), key);
}

/// Commits the batch atomically, flushes unless corked, and notifies matching
/// watchers.
///
/// An empty transaction returns without touching the engine. For a nonempty
/// batch, notifications occur only after the write, and a failed flush is
/// logged instead of panicking.
///
/// # Panics
///
/// Panics when RocksDB rejects the batch write.
#[implement(Txn)]
#[inline]
pub fn execute(self) {
	if self.is_empty() {
		return;
	}

	self.commit();
}

/// Commits the batch atomically, syncing the WAL to disk before the batch is
/// visible.
///
/// Unlike [`Txn::execute`], the batch is durable against power loss before any
/// reader or watcher sees it, even while corked. An empty transaction returns
/// without touching the engine.
///
/// # Panics
///
/// Panics when RocksDB rejects the batch write or fails to sync it. Nothing of
/// the batch is visible then, unlike after a failed sync in
/// [`Txn::try_execute`], but a batch whose sync failed may still be in the WAL
/// and come back at the next open.
#[implement(Txn)]
#[tracing::instrument(level = "trace", skip_all)]
pub fn execute_sync(mut self) {
	if self.is_empty() {
		return;
	}

	let mut options = WriteOptions::default();
	options.set_sync(true);

	self.batch
		.write(&self.engine.db, &options)
		.or_else(or_else)
		.expect("database transaction execute error");

	self.notify();
}

/// Commits an atomic batch and explicitly synchronizes the WAL to disk.
///
/// Unlike [`Txn::execute`], the durability barrier runs even while corked.
/// Watchers are notified after an accepted write, including a failed sync.
/// Empty batches perform neither a write nor a sync.
#[implement(Txn)]
#[tracing::instrument(level = "trace", skip_all)]
pub fn try_execute(self) -> Result<(), TxnError> {
	if self.is_empty() {
		return Ok(());
	}

	let txn = self.write().map_err(TxnError::Write)?;
	let synced = txn.sync().map_err(TxnError::Sync);

	txn.notify();
	synced
}

/// Commits an atomic batch and leaves its durability barrier to the caller.
///
/// A rejected write is returned and watchers are notified after an accepted
/// one, as in [`Txn::try_execute`]. Nothing is flushed or synchronized, so a
/// run of these batches ends with [`Engine::sync`] before any write that
/// depends on them. Empty batches perform no write.
#[implement(Txn)]
#[tracing::instrument(level = "trace", skip_all, err)]
pub fn try_write(self) -> Result {
	if self.is_empty() {
		return Ok(());
	}

	self.write().map(|txn| txn.notify())
}

#[implement(Txn)]
#[tracing::instrument(level = "trace", skip_all)]
fn write(mut self) -> Result<Self> {
	self.batch
		.write(&self.engine.db, &self.engine.write_options)
		.or_else(or_else)
		.map(|()| self)
}

#[implement(Txn)]
#[tracing::instrument(level = "trace", skip_all)]
fn sync(&self) -> Result { self.engine.sync() }

/// Commits the batch atomically, flushes unless corked, and notifies matchers.
///
/// Batch must not be empty. Notifications occur only after the write, and a
/// failed flush is logged instead of panicking.
///
/// # Panics
///
/// Panics when RocksDB rejects the batch write.
#[implement(Txn)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		ops = self.len(),
		bytes = self.size_in_bytes(),
	)
)]
fn commit(self) {
	debug_assert!(!self.is_empty(), "Txn must not be empty.");

	let txn = self
		.write()
		.expect("database transaction execute error");

	if !txn.engine.corked() {
		txn.engine
			.flush()
			.inspect_err(|e| error!(?e, "database flush error"))
			.ok();
	}

	txn.notify();
}

/// Notifies watchers after a successful commit for queued keys that resolve to
/// catalog maps.
///
/// Keys are parsed lazily from the batch representation and consumed in queue
/// order. Operations without a live map in the engine's startup catalog are
/// skipped.
#[implement(Txn)]
fn notify(&self) {
	for (map, key) in self.keys() {
		map.notify(key);
	}
}

/// Iterate queued put and delete keys in insertion order.
///
/// The iterator borrows keys directly from the serialized write batch without
/// materializing a container. Keys whose column families are outside the
/// startup map catalog are omitted.
///
/// # Panics
///
/// Iteration panics if a record has an unsupported operation tag, is truncated,
/// or contains a varint whose fifth byte retains its continuation bit.
#[implement(Txn)]
pub fn keys(&self) -> impl Iterator<Item = (Arc<Map>, &Slice)> + '_ {
	self.records()
		.filter_map(|Record { cf_id, key, .. }| {
			self.engine
				.map_by_cf_id(cf_id)
				.map(|map| (map, key))
		})
}

/// Iterate queued operations in insertion order.
///
/// Each record borrows its key and value from the serialized write batch, and
/// carries the column family identifier it was queued against.
///
/// # Panics
///
/// Iteration panics if a record has an unsupported operation tag, is truncated,
/// or contains a varint whose fifth byte retains its continuation bit.
#[implement(Txn)]
pub(crate) fn records(&self) -> impl Iterator<Item = Record<'_>> + '_ {
	let data = self.batch.data();

	Records {
		data: data.get(HEADER..).unwrap_or_default(),
	}
}

/// Returns the number of operations queued in the batch.
///
/// Both insertions and deletions count as one operation. Inspecting the count
/// does not execute the transaction.
#[implement(Txn)]
#[inline]
#[must_use]
pub fn len(&self) -> usize { self.batch.len() }

/// Reports whether the batch contains no queued operations.
///
/// A newly created or cleared transaction is empty. Executing an empty
/// transaction performs no database work.
#[implement(Txn)]
#[inline]
#[must_use]
pub fn is_empty(&self) -> bool { self.batch.is_empty() }

/// Returns the encoded size of the RocksDB write batch in bytes.
///
/// The size includes batch metadata and queued record data. Inspecting it does
/// not execute the transaction.
#[implement(Txn)]
#[inline]
#[must_use]
pub fn size_in_bytes(&self) -> usize { self.batch.size_in_bytes() }

/// Removes every queued operation from the transaction.
///
/// The captured database engine remains attached and the batch keeps its form,
/// so the transaction can be populated again; reads before the clear no longer
/// count toward indexing it. Executing it before another operation is queued is
/// a no-op.
#[implement(Txn)]
#[inline]
pub fn clear(&mut self) {
	self.batch.clear();
	self.read.set(false);
}

/// Indexes the batch, so point reads seek rather than scan it.
///
/// Every queued operation is replayed in order into an indexed batch, which
/// replaces the plain one. A batch holding an operation for a map outside the
/// engine's startup catalog has no handle to replay it with and stays plain,
/// still reading every operation, by scan; after such a refusal the next
/// automatic attempt waits for another point read.
#[implement(Txn)]
pub fn index(&mut self) {
	if self.is_indexed() {
		return;
	}

	let indexed = self.records().try_fold(
		Batch::indexed(self.size_in_bytes()),
		|batch, Record { cf_id, key, val }| {
			self.engine
				.map_by_cf_id(cf_id)
				.map(|map| batch.replayed(&map.cf(), key, val))
		},
	);

	match indexed {
		| Some(batch) => self.batch = batch,
		| None => self.read.set(false),
	}
}

/// Reports whether the batch is indexed, from the start or by promotion.
///
/// It stays `false` after [`Txn::index`] when promotion declined for a map
/// outside the engine's startup catalog.
#[implement(Txn)]
#[inline]
#[must_use]
pub fn is_indexed(&self) -> bool { matches!(self.batch, Batch::Indexed(_)) }

/// Queue one unencoded key and value after enforcing map ownership.
///
/// Both byte sequences are copied into the write batch without invoking the
/// database codec. The operation remains pending until [`Txn::execute`].
///
/// # Panics
///
/// Panics when the map belongs to another database engine.
#[implement(Txn)]
pub fn insert_raw<K, V>(&mut self, map: &Map, key: K, val: V)
where
	K: AsRef<Slice>,
	V: AsRef<Slice>,
{
	self.staging(map).put_cf(&map.cf(), key, val);
}

/// Checks `map` and returns the batch to queue into, indexing it first when due.
///
/// After a point read, the first staging call that finds at least
/// [`INDEX_THRESHOLD`] queued operations attempts promotion. A prefix read scans
/// the batch in either form, so it does not count.
///
/// # Panics
///
/// Panics when `map` belongs to a different database engine.
#[implement(Txn)]
fn staging(&mut self, map: &Map) -> &mut Batch {
	self.assert_map(map);

	if self.read.get() && !self.is_indexed() && self.len() >= INDEX_THRESHOLD {
		self.index();
	}

	&mut self.batch
}

/// Verifies that a map belongs to the transaction's database engine.
///
/// RocksDB identifies column families numerically within one database, so
/// accepting a foreign map could target a same-numbered column family in the
/// captured engine.
///
/// # Panics
///
/// Panics when `map` belongs to a different database engine.
#[implement(Txn)]
#[inline]
fn assert_map(&self, map: &Map) {
	assert!(
		Arc::ptr_eq(&self.engine, map.engine()),
		"transaction map belongs to a different database"
	);
}

impl<'a> Iterator for Records<'a> {
	type Item = Record<'a>;

	fn next(&mut self) -> Option<Self::Item> {
		self.data
			.is_empty()
			.is_false()
			.then(|| next_record(&mut self.data).expect("malformed write batch representation"))
	}
}

/// Extends this transaction with raw insertions across maps.
///
/// Each tuple queues its raw key and value through [`Txn::insert_raw`]. Use
/// [`Txn::put_each`] when the keys and values need serialization. Every map
/// must belong to the transaction's database engine.
///
/// # Panics
///
/// Panics when any map belongs to another database engine.
impl<'a, K, V> Extend<(&'a Map, K, V)> for Txn
where
	K: AsRef<Slice>,
	V: AsRef<Slice>,
{
	fn extend<I>(&mut self, items: I)
	where
		I: IntoIterator<Item = (&'a Map, K, V)>,
	{
		for (map, key, val) in items {
			self.insert_raw(map, key, val);
		}
	}
}

/// Extends this transaction with raw-key deletions across maps.
///
/// Each tuple queues its raw key through [`Txn::del_raw`]. Every map must
/// belong to the transaction's database engine.
///
/// # Panics
///
/// Panics when any map belongs to another database engine.
impl<'a, K> Extend<(&'a Map, K)> for Txn
where
	K: AsRef<Slice>,
{
	fn extend<I>(&mut self, items: I)
	where
		I: IntoIterator<Item = (&'a Map, K)>,
	{
		for (map, key) in items {
			self.del_raw(map, key);
		}
	}
}

/// Decodes one record into its column family identifier, key and value.
///
/// The key and a put's value borrow the batch representation; a delete has no
/// value. Unsupported tags, truncated fields, and varints whose fifth byte
/// retains its continuation bit return `None` and may leave the input advanced
/// through the parsed prefix.
pub(crate) fn next_record<'a>(data: &mut Key<'a>) -> Option<Record<'a>> {
	let (&tag, rest) = data.split_first()?;
	*data = rest;

	let tag = Tag::try_from(tag).ok()?;

	let cf_id = match tag {
		| Tag::Value | Tag::Deletion => 0,
		| Tag::CfValue | Tag::CfDeletion => take_varint32(data)?,
	};

	let key = take_varstring(data)?;

	let val = match tag {
		| Tag::Deletion | Tag::CfDeletion => None,
		| Tag::Value | Tag::CfValue => Some(take_varstring(data)?),
	};

	Some(Record { cf_id, key, val })
}

/// Takes one length-prefixed byte string from the front of a batch record.
///
/// The returned slice borrows the original batch representation, and `data`
/// advances past it. Invalid lengths or truncated input return `None`.
fn take_varstring<'a>(data: &mut Key<'a>) -> Option<Key<'a>> {
	let len = take_varint32(data)?.try_into().ok()?;

	let (string, rest) = data.split_at_checked(len)?;
	*data = rest;

	Some(string)
}

/// Takes one RocksDB varint32 from the front of a batch record.
///
/// The parser consumes at most five bytes and advances `data` as bytes are
/// read. A missing byte or a continuation bit on the fifth byte returns `None`.
fn take_varint32(data: &mut &Slice) -> Option<u32> {
	let mut result = 0_u32;

	for shift in (0_u32..32).step_by(7) {
		let (&byte, rest) = data.split_first()?;
		*data = rest;
		result |= u32::from(byte & 0x7F).checked_shl(shift)?;

		if byte & 0x80 == 0 {
			return Some(result);
		}
	}

	None
}

/// Estimates write-batch capacity for a reusable sequence of raw pairs.
///
/// The estimate includes the fixed header, worst-case per-operation metadata,
/// and payload lengths. Saturating arithmetic prevents an oversized input from
/// wrapping the reservation.
fn size_hint<'a, K, V, I>(items: I) -> usize
where
	I: Iterator<Item = (&'a K, &'a V)>,
	K: AsRef<Slice> + 'a,
	V: AsRef<Slice> + 'a,
{
	items.fold(HEADER, |capacity_bytes, (key, val)| {
		capacity_bytes
			.saturating_add(PER_OP)
			.saturating_add(key.as_ref().len())
			.saturating_add(val.as_ref().len())
	})
}
