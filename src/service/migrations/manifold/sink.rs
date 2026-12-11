//! Takes the rows a room's build produces: the migration writes them in
//! bounded batches, and its estimator counts them.

#[cfg(test)]
mod tests;

use tuwunel_core::{Result, implement};

use crate::{
	Services,
	rooms::{manifold::Put, short::ShortStateHash},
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
	}
}

impl Sink for Stage<'_> {
	fn put(&mut self, put: Put) -> Result {
		self.batch.push(put);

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
