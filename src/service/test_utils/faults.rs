//! Reads a test fails on demand.
//!
//! A service holds a [`Fault`] for each read a test can fail, and passes that
//! read's result through it at the read. The service's own handling of the
//! result after it is what the test exercises. A [`Damage`] fails every read of
//! one column instead, with the error the storage engine gives for a corrupt
//! block.

use std::{
	fs::{File, read},
	io::{Error as IoError, Read, copy, repeat},
	path::{Path, PathBuf},
	sync::atomic::{AtomicBool, Ordering},
};

use futures::{
	Stream, StreamExt,
	future::{
		Either::{Left, Right},
		ready,
	},
	stream::once,
};
use tuwunel_core::{
	Error, Result, implement,
	itertools::Itertools,
	utils::{BoolExt, math::u64_from_usize_saturating, stream::TryReadyExt},
};

use crate::Services;

/// A read a test makes fail.
///
/// It passes the read's results through until the test calls `fail`, and again
/// once it calls `recover`.
#[derive(Debug, Default)]
pub(crate) struct Fault(AtomicBool);

/// The table files a test overwrote, each with the bytes it held.
///
/// The column stays unreadable until the test repairs it: dropping this leaves
/// the files as they are.
#[must_use = "the column stays unreadable until its damage is repaired"]
pub(crate) struct Damage(Vec<SavedTable>);

type SavedTable = (PathBuf, Vec<u8>);

const FAILED: &str = "the test failed the read";

/// Fails the read from now on.
///
/// Every later read through this fault fails until the test lets it recover.
#[implement(Fault)]
pub(crate) fn fail(&self) { self.0.store(true, Ordering::Relaxed); }

/// Lets the read succeed again.
///
/// Later reads pass their own results through, as before the test called
/// `fail`.
#[implement(Fault)]
pub(crate) fn recover(&self) { self.0.store(false, Ordering::Relaxed); }

/// Returns the read's result, or an error once the test has failed the read.
///
/// The error replaces whatever the read returned, an error of its own
/// included.
#[implement(Fault)]
pub(crate) fn read<T>(&self, result: Result<T>) -> Result<T> { self.read_or(result, failure) }

/// Returns the read's result, or a transient I/O error once the test has failed
/// the read.
///
/// The error is one a retry may clear, unlike the damage that `read` reports.
#[implement(Fault)]
pub(crate) fn read_io<T>(&self, result: Result<T>) -> Result<T> {
	self.read_or(result, || Err(IoError::other("the test interrupted the read").into()))
}

#[implement(Fault)]
fn read_or<T>(&self, result: Result<T>, failure: impl FnOnce() -> Result<T>) -> Result<T> {
	self.failed()
		.is_false()
		.then_some(result)
		.unwrap_or_else(failure)
}

/// Passes a scan's items, or once the test has failed the read, its first item
/// and then an error.
///
/// A failed scan forwards at most one of its items, then yields the error.
#[implement(Fault)]
pub(crate) fn scan<Items, T>(
	&self,
	items: Items,
) -> impl Stream<Item = Result<T>> + Send + use<Items, T>
where
	Items: Stream<Item = Result<T>> + Send,
	T: Send,
{
	if self.failed().is_false() {
		Right(items)
	} else {
		Left(items.take(1).chain(once(ready(failure()))))
	}
}

#[implement(Fault)]
#[inline]
fn failed(&self) -> bool { self.0.load(Ordering::Relaxed) }

fn failure<T>() -> Result<T> { Err(failed_read()) }

/// Overwrites a column's table files, so every read that reaches one fails.
///
/// The column's rows are flushed to its files first. The error is a corruption,
/// not one a retry clears. The fixture sets `rocksdb.cache_capacity_mb` to zero,
/// since a block left in the cache still reads.
///
/// # Panics
///
/// Panics when the column can still be read to its end, so no test passes on a
/// cached block or an empty column.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%column,
	),
)]
pub(crate) async fn damage(services: &Services, column: &str) -> Result<Damage> {
	let map = &services.db[column];
	let engine = &services.db.engine;

	map.sort()?;
	engine.wait_compactions_blocking()?;

	let tables = engine
		.file_list()
		.filter_ok(|file| file.column_family_name == column)
		.map_ok(|file| Path::new(&file.directory).join(file.name.trim_start_matches('/')))
		.map(|table| table.and_then(overwritten))
		.try_collect()?;

	let read = map
		.raw_keys()
		.ready_try_for_each(|_| Ok(()))
		.await;

	assert!(read.is_err_and(|error| error.is_io()), "{column} still reads to its end");

	Ok(Damage(tables))
}

fn overwritten(table: PathBuf) -> Result<SavedTable> {
	let held = read(&table)?;
	let len = u64_from_usize_saturating(held.len());

	overwrite(&table, repeat(0xFF).take(len))?;

	Ok((table, held))
}

impl Damage {
	/// Writes back what the files held, so the column reads again.
	///
	/// A write that fails leaves the files after it damaged.
	pub(crate) fn repair(self) -> Result {
		self.0
			.iter()
			.try_for_each(|(table, held)| overwrite(table, held.as_slice()))
	}
}

/// Writes over a file in place, keeping its length.
///
/// The storage engine holds the file open, so it is never truncated.
fn overwrite(table: &Path, mut bytes: impl Read) -> Result {
	let mut table = File::options().write(true).open(table)?; // io::copy takes &mut

	copy(&mut bytes, &mut table)?;

	Ok(())
}

/// The error a failed read returns.
///
/// Reads and scans fail with the same database error, which a test compares
/// against.
pub(crate) fn failed_read() -> Error { Error::Database(FAILED.into()) }

/// Reports whether a read gave the error of [`failed_read`].
///
/// A missing row, or any other error, gives `false`.
pub(crate) fn refused<T>(read: &Result<T>) -> bool {
	matches!(read, Err(Error::Database(message)) if message == FAILED)
}
