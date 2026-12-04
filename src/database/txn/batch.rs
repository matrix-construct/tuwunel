//! The write batch behind a transaction, plain or indexed.
//!
//! Both forms hold the same batch representation and commit it with one atomic
//! write. The indexed form also keeps an index of the newest operation on each
//! column and key, which a point read seeks instead of scanning.

use rocksdb::{AsColumnFamilyRef, Error, WriteBatch, WriteBatchWithIndex, WriteOptions};
use tuwunel_core::implement;

use crate::{Slice, engine::Db};

pub(super) enum Batch {
	/// Appends operations; point reads scan the representation.
	Plain(WriteBatch),

	/// Appends operations and indexes the newest one on each key.
	Indexed(WriteBatchWithIndex),
}

/// The index keeps only the newest operation on a key, as a point read needs.
const OVERWRITE_KEY: bool = true;

/// Creates an empty indexed batch with reserved representation capacity.
#[implement(Batch)]
pub(super) fn indexed(reserved_bytes: usize) -> Self {
	Self::Indexed(WriteBatchWithIndex::new(reserved_bytes, OVERWRITE_KEY))
}

/// Queues one replayed operation, a put with its value or a delete.
#[implement(Batch)]
pub(super) fn replayed(
	mut self,
	cf: &impl AsColumnFamilyRef,
	key: &Slice,
	val: Option<&Slice>,
) -> Self {
	match val {
		| Some(val) => self.put_cf(cf, key, val),
		| None => self.delete_cf(cf, key),
	}

	self
}

#[implement(Batch)]
pub(super) fn put_cf<K, V>(&mut self, cf: &impl AsColumnFamilyRef, key: K, val: V)
where
	K: AsRef<Slice>,
	V: AsRef<Slice>,
{
	match self {
		| Self::Plain(batch) => batch.put_cf(cf, key, val),
		| Self::Indexed(batch) => batch.put_cf(cf, key, val),
	}
}

#[implement(Batch)]
pub(super) fn delete_cf<K>(&mut self, cf: &impl AsColumnFamilyRef, key: K)
where
	K: AsRef<Slice>,
{
	match self {
		| Self::Plain(batch) => batch.delete_cf(cf, key),
		| Self::Indexed(batch) => batch.delete_cf(cf, key),
	}
}

/// Writes the batch atomically under `options`.
///
/// RocksDB records the write's sequence number in the batch, so it is borrowed
/// mutably.
#[implement(Batch)]
pub(super) fn write(&mut self, db: &Db, options: &WriteOptions) -> Result<(), Error> {
	match self {
		| Self::Plain(batch) => db.write_opt(batch, options),
		| Self::Indexed(batch) => db.write_wbwi_opt(batch, options),
	}
}

/// Returns the batch representation: a header, then each record in order.
#[implement(Batch)]
pub(super) fn data(&self) -> &Slice {
	match self {
		| Self::Plain(batch) => batch.data(),
		| Self::Indexed(batch) => batch.data(),
	}
}

#[implement(Batch)]
pub(super) fn len(&self) -> usize {
	match self {
		| Self::Plain(batch) => batch.len(),
		| Self::Indexed(batch) => batch.len(),
	}
}

#[implement(Batch)]
pub(super) fn is_empty(&self) -> bool {
	match self {
		| Self::Plain(batch) => batch.is_empty(),
		| Self::Indexed(batch) => batch.is_empty(),
	}
}

#[implement(Batch)]
pub(super) fn size_in_bytes(&self) -> usize {
	match self {
		| Self::Plain(batch) => batch.size_in_bytes(),
		| Self::Indexed(batch) => batch.size_in_bytes(),
	}
}

/// Removes every queued operation, keeping the form.
#[implement(Batch)]
pub(super) fn clear(&mut self) {
	match self {
		| Self::Plain(batch) => batch.clear(),
		| Self::Indexed(batch) => batch.clear(),
	}
}
