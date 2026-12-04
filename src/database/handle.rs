//! Point queries return a handle to stored or staged bytes.
//!
//! A handle keeps the RocksDB slice pin alive, or borrows a value staged in a
//! transaction, while exposing the bytes through standard reference traits.
//! Callers can deserialize directly from them or copy them into owned storage.

use std::{fmt, fmt::Debug, ops::Deref};

use rocksdb::DBPinnableSlice;
use serde::{Deserialize, Serialize, Serializer};
use tuwunel_core::Result;

use crate::{Deserialized, Slice, keyval::deserialize_val};

/// A handle exposes the bytes of one value, stored or staged.
///
/// The handle keeps its underlying [`DBPinnableSlice`] alive, or borrows the
/// transaction's batch, and dereferences to [`Slice`] without an additional
/// copy. Convert it into `Vec<u8>` when the bytes must outlive the handle.
pub struct Handle<'a> {
	val: Source<'a>,
}

enum Source<'a> {
	Pinned(DBPinnableSlice<'a>),
	Staged(&'a Slice),
}

impl<'a> From<DBPinnableSlice<'a>> for Handle<'a> {
	fn from(val: DBPinnableSlice<'a>) -> Self { Self { val: Source::Pinned(val) } }
}

impl<'a> From<&'a Slice> for Handle<'a> {
	fn from(val: &'a Slice) -> Self { Self { val: Source::Staged(val) } }
}

impl Debug for Handle<'_> {
	// The pinned slice's address is the informative content here.
	#[expect(clippy::pointer_format)]
	fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
		let val: &Slice = self;
		let ptr = val.as_ptr();
		let len = val.len();
		write!(out, "Handle {{val: {{ptr: {ptr:?}, len: {len}}}}}")
	}
}

impl Serialize for Handle<'_> {
	#[inline]
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		let bytes: &Slice = self;
		serializer.serialize_bytes(bytes)
	}
}

impl Deserialized for Result<Handle<'_>> {
	#[inline]
	fn map_de<T, U, F>(self, f: F) -> Result<U>
	where
		F: FnOnce(T) -> U,
		T: for<'de> Deserialize<'de>,
	{
		self?.map_de(f)
	}
}

impl<'a> Deserialized for Result<&'a Handle<'a>> {
	#[inline]
	fn map_de<T, U, F>(self, f: F) -> Result<U>
	where
		F: FnOnce(T) -> U,
		T: for<'de> Deserialize<'de>,
	{
		self.and_then(|handle| handle.map_de(f))
	}
}

impl<'a> Deserialized for &'a Handle<'a> {
	#[inline]
	fn map_de<T, U, F>(self, f: F) -> Result<U>
	where
		F: FnOnce(T) -> U,
		T: for<'de> Deserialize<'de>,
	{
		deserialize_val(self.as_ref()).map(f)
	}
}

impl From<Handle<'_>> for Vec<u8> {
	fn from(handle: Handle<'_>) -> Self { handle.deref().to_vec() }
}

impl Deref for Handle<'_> {
	type Target = Slice;

	#[inline]
	fn deref(&self) -> &Self::Target {
		match &self.val {
			| Source::Pinned(val) => val,
			| Source::Staged(val) => val,
		}
	}
}

impl AsRef<Slice> for Handle<'_> {
	#[inline]
	fn as_ref(&self) -> &Slice { self }
}
