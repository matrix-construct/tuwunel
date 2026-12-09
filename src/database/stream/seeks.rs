use std::pin::Pin;

use futures::{
	Stream,
	task::{Context, Poll},
};
use tuwunel_core::{
	Err, Result,
	either::Either::{self, Left, Right},
	implement,
};

#[cfg(test)]
use super::Moves;
use super::{RESEEK_AFTER, State, runs::split_run};
use crate::{KeyBuf, keyval::KeyVal};

/// One key's item: the projection of its run's row, `None` when the run holds
/// no such row, or an error.
///
/// A damaged row or a failed projection is one key's error, and the cursor goes
/// on to the next key.
type Answer<T> = Result<Option<T>>;

/// Answers each key of an ascending sequence from one iterator.
///
/// A key is a run's key, its separator and an eight-byte stored position, and
/// its run is everything before that position. A key's item is the projection of
/// the first row at or after the key when that row is in the key's run, `None`
/// when the row is another run's or the map ended, and an error when the row
/// shares the run's bytes at another length. A projection's error is that key's
/// item, and an iterator error is yielded once and ends the stream.
///
/// The cursor steps a bounded number of rows toward a key and then reseeks its
/// own iterator instead. It stays on the row that answered, so the next key
/// starts from there.
pub(crate) struct Seeks<'a, I, F> {
	state: State<'a>,
	/// The first key, the initial seek's target, held until the first poll
	/// answers it.
	first: Option<KeyBuf>,
	keys: I,
	project: F,
	done: bool,
}

impl<I, F, T> Stream for Seeks<'_, I, F>
where
	I: Iterator,
	I::Item: AsRef<[u8]>,
	F: for<'k> Fn(KeyVal<'k>) -> Result<T>,
{
	type Item = Answer<T>;

	fn poll_next(self: Pin<&mut Self>, _ctx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.get_mut();

		if this.done {
			return Poll::Ready(None);
		}

		let item = this.next_key().map(|key| this.answer(key));

		// Database cursors never pend after the initial seek.
		Poll::Ready(item)
	}
}

// No field is structurally pinned, so neither the keys nor the projection need
// be Unpin.
impl<I, F> Unpin for Seeks<'_, I, F> {}

#[implement(Seeks, generics = "<'a, I, F>", params = "<'a, I, F>")]
pub(crate) fn new(state: State<'a>, first: KeyBuf, keys: I, project: F) -> Self {
	Self {
		state,
		first: Some(first),
		keys,
		project,
		done: false,
	}
}

#[cfg(test)]
#[implement(Seeks, generics = "<'a, I, F>", params = "<'a, I, F>")]
#[inline]
pub(crate) fn moves(&self) -> Moves { self.state.moves }

/// Takes the next key, the first before the caller's, and ends the stream once
/// none is left.
///
/// The caller's iterator is not asked again after its end, fused or not.
#[implement(Seeks, generics = "<'a, I, F>", params = "<'a, I, F>")]
fn next_key(&mut self) -> Option<Either<KeyBuf, I::Item>>
where
	I: Iterator,
{
	let key = self
		.first
		.take()
		.map(Left)
		.or_else(|| self.keys.next().map(Right));

	self.done = key.is_none();
	key
}

#[implement(Seeks, generics = "<'a, I, F>", params = "<'a, I, F>")]
fn answer<T>(&mut self, key: impl AsRef<[u8]>) -> Answer<T>
where
	F: for<'k> Fn(KeyVal<'k>) -> Result<T>,
{
	let key = key.as_ref();

	approach(&mut self.state, key);
	self.landed(key).unwrap_or_else(|| self.rowless())
}

/// Moves the cursor to the first row at or after `key`: a step at a time for up
/// to [`RESEEK_AFTER`] rows, then one reseek.
///
/// A cursor already there, or holding no row, stays put, so a failed status
/// stays for the caller to yield.
fn approach(state: &mut State<'_>, key: &[u8]) {
	for _ in 0..RESEEK_AFTER {
		if !before(state, key) {
			return;
		}

		state.step();
	}

	if before(state, key) {
		state.reseek(key);
	}
}

fn before(state: &State<'_>, key: &[u8]) -> bool {
	state.fetch_key().is_some_and(|row| row < key)
}

/// Answers a key from the row the cursor landed on, or `None` when it holds no
/// row.
///
/// A row that shares the key's run bytes at another length is no run's row, so
/// it is an error item, as the run cursor yields one. The projection consumes the
/// borrowed row before the iterator moves again, so the item holds none of its
/// bytes.
#[implement(Seeks, generics = "<'a, I, F>", params = "<'a, I, F>")]
fn landed<T>(&self, key: &[u8]) -> Option<Answer<T>>
where
	F: for<'k> Fn(KeyVal<'k>) -> Result<T>,
{
	let run = split_run(key);

	debug_assert!(run.is_some(), "merge keys must be run keys");

	let (row, val) = self.state.fetch()?;
	let answer = match run.is_some_and(|run| row.starts_with(run)) {
		| false => Ok(None),
		| true if row.len() != key.len() =>
			Err!(Database("A row in a merge key's run is not a run's row.")),
		| true => (self.project)((row, val)).map(Some),
	};

	Some(answer)
}

/// Answers a key the cursor holds no row for: `None` past the map's last row,
/// or the iterator's error, which ends the stream.
///
/// Past the last row every later key is answered `None` in turn, one item per
/// key. An error ends the stream instead, since a reseek would clear it.
#[implement(Seeks, generics = "<'a, I, F>", params = "<'a, I, F>")]
fn rowless<T>(&mut self) -> Answer<T> {
	let error = self.state.error();

	self.done = error.is_some();
	error.map_or(Ok(None), Err)
}
