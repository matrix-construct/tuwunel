mod items;
mod items_rev;
mod keys;
mod keys_rev;
mod runs;
mod seeks;

use std::{mem::replace, sync::Arc};

use rocksdb::{DBRawIteratorWithThreadMode, ReadOptions};
use tuwunel_core::{Error, Result, implement};

pub use self::runs::RESEEK_AFTER;
pub(crate) use self::{
	items::Items, items_rev::ItemsRev, keys::Keys, keys_rev::KeysRev, runs::Runs, seeks::Seeks,
};
use crate::{
	Map, Slice,
	engine::Db,
	keyval::{Key, KeyVal, Val},
	util::{is_incomplete, map_err},
};

/// Owns a RocksDB raw iterator and its initial positioning state.
///
/// The iterator borrows the map's engine for `'a`. The flags distinguish the
/// first poll from later cursor movement and record whether an explicit seek
/// position has already been chosen.
pub(crate) struct State<'a> {
	inner: Inner<'a>,
	seek: bool,
	init: bool,
	#[cfg(test)]
	moves: Moves,
}

/// Counts an iterator's movements after its initial seek, so a test can bound
/// them.
///
/// The counts fit the padding after the state's flags, so a test build's pool
/// commands keep their size.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Moves {
	pub(crate) steps: u16,
	pub(crate) seeks: u16,
}

/// Defines the polling operations shared by database cursor streams.
///
/// Implementations position a [`State`], fetch one borrowed item, and surface
/// RocksDB cursor errors; a cursor error ends the stream once it is yielded.
/// Borrowed items remain valid only until the next cursor movement and must be
/// owned before they are retained.
pub(crate) trait Cursor<'a, T>: Send {
	fn state(&self) -> &State<'a>;

	fn state_mut(&mut self) -> &mut State<'a>;

	fn count(&self) -> (usize, Option<usize>);

	fn fetch(&self) -> Option<T>;

	fn seek(&mut self);

	#[inline]
	fn get(&self) -> Option<Result<T>> {
		self.fetch()
			.map(Ok)
			.or_else(|| self.state().error().map(Err))
	}

	/// Advances the cursor and fetches one item.
	///
	/// RocksDB keeps an iterator's error until the next seek, so once a poll
	/// yields that error, later polls return `None`.
	#[inline]
	fn seek_and_get(&mut self) -> Option<Result<T>> {
		if self.state().is_terminated() {
			return None;
		}

		self.seek();
		self.get()
	}
}

type Inner<'a> = DBRawIteratorWithThreadMode<'a, Db>;
type From<'a> = Option<Key<'a>>;

impl<'a> State<'a> {
	#[inline]
	pub(super) fn new(map: &'a Arc<Map>, opts: ReadOptions) -> Self {
		Self {
			init: true,
			seek: false,
			inner: map
				.engine()
				.db
				.raw_iterator_cf_opt(&map.cf(), opts),
			#[cfg(test)]
			moves: Moves::default(),
		}
	}

	#[inline]
	#[tracing::instrument(level = "trace", skip_all)]
	pub(super) fn init_fwd(mut self, from: From<'_>) -> Self {
		debug_assert!(self.init, "init must be set to make this call");
		debug_assert!(!self.seek, "seek must not be set to make this call");

		if let Some(key) = from {
			self.inner.seek(key);
		} else {
			self.inner.seek_to_first();
		}

		self.seek = true;
		self
	}

	#[inline]
	#[tracing::instrument(level = "trace", skip_all)]
	pub(super) fn init_rev(mut self, from: From<'_>) -> Self {
		debug_assert!(self.init, "init must be set to make this call");
		debug_assert!(!self.seek, "seek must not be set to make this call");

		if let Some(key) = from {
			self.inner.seek_for_prev(key);
		} else {
			self.inner.seek_to_last();
		}

		self.seek = true;
		self
	}

	#[inline]
	#[cfg_attr(unabridged, tracing::instrument(level = "trace", skip_all))]
	pub(super) fn seek_fwd(&mut self) {
		if !replace(&mut self.init, false) {
			self.inner.next();
		} else if !self.seek {
			self.inner.seek_to_first();
		}
	}

	#[inline]
	#[cfg_attr(unabridged, tracing::instrument(level = "trace", skip_all))]
	pub(super) fn seek_rev(&mut self) {
		if !replace(&mut self.init, false) {
			self.inner.prev();
		} else if !self.seek {
			self.inner.seek_to_last();
		}
	}

	#[inline]
	#[expect(clippy::unused_self)]
	#[tracing::instrument(level = "trace", skip_all, ret)]
	pub(super) fn count_fwd(&self) -> (usize, Option<usize>) { (0, None) }

	#[inline]
	#[expect(clippy::unused_self)]
	#[tracing::instrument(level = "trace", skip_all, ret)]
	pub(super) fn count_rev(&self) -> (usize, Option<usize>) { (0, None) }

	#[inline]
	fn fetch_key(&self) -> Option<Key<'_>> { self.inner.key() }

	#[inline]
	fn _fetch_val(&self) -> Option<Val<'_>> { self.inner.value() }

	#[inline]
	fn fetch(&self) -> Option<KeyVal<'_>> { self.inner.item() }

	pub(super) fn is_incomplete(&self) -> bool {
		matches!(self.status(), Some(e) if is_incomplete(&e))
	}

	#[inline]
	pub(super) fn status(&self) -> Option<rocksdb::Error> { self.inner.status().err() }

	#[inline]
	pub(super) fn valid(&self) -> bool { self.inner.valid() }
}

/// Whether a stream over this iterator has ended: polled before and no longer
/// valid.
///
/// Before the first poll an invalid iterator still holds the initial seek's
/// status, which that poll yields.
#[implement(State, generics = "<'a>", params = "<'a>")]
#[inline]
pub(super) fn is_terminated(&self) -> bool { !self.init && !self.valid() }

#[implement(State, generics = "<'a>", params = "<'a>")]
#[inline]
pub(super) fn error(&self) -> Option<Error> { self.status().map(map_err) }

#[implement(State, generics = "<'a>", params = "<'a>")]
#[inline]
pub(super) fn step(&mut self) {
	#[cfg(test)]
	self.moves.stepped();

	self.inner.next();
}

/// Positions the iterator at the first key at or after `key`.
///
/// The iterator, and so its implicit snapshot, stays the same. A seek clears a
/// failed status, so a caller never reseeks after an error.
#[implement(State, generics = "<'a>", params = "<'a>")]
#[inline]
pub(super) fn reseek(&mut self, key: &[u8]) {
	#[cfg(test)]
	self.moves.sought();

	self.inner.seek(key);
}

#[cfg(test)]
#[implement(Moves)]
fn stepped(&mut self) { self.steps = self.steps.saturating_add(1); }

#[cfg(test)]
#[implement(Moves)]
fn sought(&mut self) { self.seeks = self.seeks.saturating_add(1); }

/// Extends both borrows in a cursor key-value pair to the stream lifetime.
///
/// The returned pair remains valid only until the next cursor movement. This
/// helper delegates each component to [`slice_longevity`] and carries the same
/// lifetime contract.
fn keyval_longevity<'a, 'b: 'a>(item: KeyVal<'a>) -> KeyVal<'b> {
	(slice_longevity::<'a, 'b>(item.0), slice_longevity::<'a, 'b>(item.1))
}

/// Extends a RocksDB cursor slice borrow to the stream lifetime.
///
/// The extension bridges `Stream`'s fixed item type and does not extend the
/// underlying storage validity. The returned reference becomes invalid when the
/// cursor next moves, so callers must not retain it across a poll.
fn slice_longevity<'a, 'b: 'a>(item: &'a Slice) -> &'b Slice {
	// SAFETY: The lifetime of the data returned by the rocksdb cursor is only valid
	// between each movement of the cursor. It is hereby unsafely extended to match
	// the lifetime of the cursor itself. This is due to the limitation of the
	// Stream trait where the Item is incapable of conveying a lifetime; this is due
	// to GAT's being unstable during its development. This unsafety can be removed
	// as soon as this limitation is addressed by an upcoming version.
	//
	// We have done our best to mitigate the implications of this in conjunction
	// with the deserialization API such that borrows being held across movements of
	// the cursor do not happen accidentally. The compiler will still error when
	// values herein produced try to leave a closure passed to a StreamExt API. But
	// escapes can happen if you explicitly and intentionally attempt it, and there
	// will be no compiler error or warning. This is primarily the case with
	// calling collect() without a preceding map(ToOwned::to_owned). A collection
	// of references here is illegal, but this will not be enforced by the compiler.
	unsafe { std::mem::transmute(item) }
}
