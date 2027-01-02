//! Takes the rows a room's build produces: the migration writes them in
//! bounded batches, and its estimator counts them.

#[cfg(test)]
mod tests;

use tuwunel_core::{Result, implement};

use crate::{
	Services,
	rooms::{
		manifold::{Current, Put, Row},
		short::ShortStateHash,
	},
};

type Puts = Vec<Put>;

/// Rows per write; a starting value, to be set from measurements of real
/// stores.
const BATCH: usize = 4096;

/// Takes the rows a builder produces, a room at a time.
///
/// The builder hands every row of a room to one sink, then ends the room, so
/// the migration and its estimator share the build.
pub trait Sink {
	/// Takes one row.
	///
	/// The sink may hold the row until a later call; the builder relies only on
	/// a room's rows being taken by the time the room ends.
	///
	/// # Errors
	///
	/// A write the sink makes on the way fails.
	fn put(&mut self, put: Put) -> Result;

	/// Draws the position of a room's tail copy.
	///
	/// The position names a new chain version, so it must exceed every handle
	/// the migration places.
	///
	/// # Errors
	///
	/// The sink cannot draw one.
	fn position(&mut self) -> Result<ShortStateHash>;

	/// Ends a room, its rows taken.
	///
	/// The sink finishes what it holds for the room before the next room's
	/// reads begin.
	///
	/// # Errors
	///
	/// A write the sink makes on the way fails.
	fn room_done(&mut self) -> Result;
}

/// Writes the migration's rows in batches and draws its positions from the
/// global counter.
///
/// Its writes are not synced; the caller syncs before anything depends on them.
pub struct Stage<'a> {
	services: &'a Services,
	batch: Puts,
	rows: u64,
}

/// Rows and the bytes their keys and values encode to.
///
/// Each figure saturates at `u64::MAX` rather than wrap.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Total {
	/// Rows counted.
	pub rows: u64,

	/// Their keys' and values' bytes together.
	pub bytes: u64,
}

/// Counts every row the migration writes, by map, and writes nothing.
///
/// The estimator's sink: its positions draw no count, so a dry run leaves the
/// counter as it found it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Count {
	/// Main map rows.
	pub main: Total,

	/// Side map rows.
	pub side: Total,

	/// Index map rows.
	pub index: Total,

	/// Version rows of the meta map.
	pub meta: Total,

	/// Group tail rows of the meta map.
	pub tail: Total,

	/// Current state rows.
	pub current: Total,
}

/// Starts a sink writing into the services' database.
///
/// The batch starts empty; the first write waits until it fills or the room
/// ends.
#[implement(Stage, generics = "<'a>", params = "<'a>")]
#[must_use]
pub fn new(services: &'a Services) -> Self {
	Self {
		services,
		batch: Puts::with_capacity(BATCH),
		rows: 0,
	}
}

/// Returns how many rows this sink has taken.
///
/// The count includes rows still waiting in the batch.
#[implement(Stage, params = "<'_>")]
#[inline]
#[must_use]
pub fn rows(&self) -> u64 { self.rows }

impl Sink for Stage<'_> {
	fn put(&mut self, put: Put) -> Result {
		self.batch.push(put);
		self.rows = self.rows.saturating_add(1);

		if self.batch.len() < BATCH {
			return Ok(());
		}

		self.flush()
	}

	// No reader runs during the migration, so the count is retired at once.
	fn position(&mut self) -> Result<ShortStateHash> { Ok(*self.services.globals.next_count()) }

	fn room_done(&mut self) -> Result { self.flush() }
}

/// Writes the pending rows in one batch.
///
/// An empty batch opens no transaction.
#[implement(Stage, params = "<'_>")]
fn flush(&mut self) -> Result {
	if self.batch.is_empty() {
		return Ok(());
	}

	let manifold = &self.services.manifold;
	let txn = self.services.db.txn();

	manifold
		.stage_rows(txn, self.batch.drain(..))
		.try_write()
}

impl Sink for Count {
	fn put(&mut self, put: Put) -> Result {
		match put {
			| Put::Main(row) => self.main = self.main.add(&row),
			| Put::Side(row) => self.side = self.side.add(&row),
			| Put::Index(row) => self.index = self.index.add(&row),
			| Put::Meta(row) => self.meta = self.meta.add(&row),
			| Put::Tail(row) => self.tail = self.tail.add(&row),
		}

		Ok(())
	}

	// Above every handle, so a copy's position rises; a dry run draws no count.
	fn position(&mut self) -> Result<ShortStateHash> { Ok(ShortStateHash::MAX) }

	fn room_done(&mut self) -> Result { Ok(()) }
}

/// Returns the count with a room's current state rows added.
///
/// The by-value form of [`Count::current`], for a count carried through a
/// fold.
#[implement(Count)]
#[must_use]
pub fn with_current<Rows>(mut self, rows: Rows) -> Self
where
	Rows: IntoIterator<Item = Current>,
{
	self.current(rows);
	self
}

/// Counts a room's current state rows, apart from [`Sink::put`].
///
/// The caller passes the rows `current_rows` emits for the room's head state.
#[implement(Count)]
pub fn current<Rows>(&mut self, rows: Rows)
where
	Rows: IntoIterator<Item = Current>,
{
	self.current = rows
		.into_iter()
		.fold(self.current, |total, row| match row {
			| Current::Cell(row) | Current::Version(row) => total.add(&row),
			| Current::Removed(_) => total,
		});
}

#[implement(Total)]
fn add<Value>(self, Row { key, value }: &Row<Value>) -> Self
where
	Value: AsRef<[u8]>,
{
	let bytes = key.len().saturating_add(value.as_ref().len());
	let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);

	self.saturating_add(Self { rows: 1, bytes })
}

/// Adds two totals.
///
/// Rows and bytes saturate independently at `u64::MAX`.
#[implement(Total)]
#[must_use]
pub fn saturating_add(self, other: Self) -> Self {
	Self {
		rows: self.rows.saturating_add(other.rows),
		bytes: self.bytes.saturating_add(other.bytes),
	}
}
