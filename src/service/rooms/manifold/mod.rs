//! Room state kept as versioned cells.
//!
//! A cell is an event type and state key, and a version of a room's state
//! records only the cells it changes. The main map holds each cell's values
//! along a room's chain of versions and the side map those of versions that
//! branch from it; the index map holds the cells each version changed, and the
//! meta map where each state hash sits among them. A fifth map holds each room's
//! current state: one row per present cell, and one naming the chain version they
//! are the state of.

mod current;
pub mod index;
pub mod key;
pub mod meta;
mod read;
#[cfg(test)]
pub(crate) mod tests;
mod write;

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;

use tuwunel_core::Result;
use tuwunel_database::Map;

pub use self::{
	read::{At, Version},
	write::{
		Before, Chained, Change, Current, Derived, Grouped, Handles, Prepared, Prev, Put, Row,
		Staged, current_rows, version_rows,
	},
};
#[cfg(test)]
use crate::test_utils::{Fault, Park};
use crate::{Args, service::make_name, services::OnceServices};

/// Holds room state as versioned cells over five maps.
///
/// Building the service binds the five column families by name.
pub struct Service {
	db: Data,
	services: Arc<OnceServices>,

	/// Stops a full read of a room's current state between its version row and its
	/// first cell.
	#[cfg(test)]
	pub(crate) current_park: Park,

	/// Fails the meta reads that resolve a handle or find whose version it is.
	#[cfg(test)]
	pub(crate) meta_read: Fault,

	/// Replaces the next chain position drawn, when nonzero, to test the
	/// refusal of one that does not rise.
	#[cfg(test)]
	pub(crate) next_position: AtomicU64,

	/// Fails the read of a prev event's row under the room's state lock.
	#[cfg(test)]
	pub(crate) prev_row: Fault,

	/// Fails the read of a group's tail row.
	#[cfg(test)]
	pub(crate) tail_read: Fault,
}

struct Data {
	roomcell_shorteventid: Arc<Map>,
	roomcellposition_shorteventid: Arc<Map>,
	roomgroupcellposition_shorteventid: Arc<Map>,
	roomposition_changedcells: Arc<Map>,
	shortstatehash_statemeta: Arc<Map>,
}

impl crate::Service for Service {
	fn build(args: &Args<'_>) -> Result<Arc<Self>> {
		let db = Data {
			roomcell_shorteventid: args.db["roomcell_shorteventid"].clone(),
			roomcellposition_shorteventid: args.db["roomcellposition_shorteventid"].clone(),
			roomgroupcellposition_shorteventid: args.db["roomgroupcellposition_shorteventid"]
				.clone(),
			roomposition_changedcells: args.db["roomposition_changedcells"].clone(),
			shortstatehash_statemeta: args.db["shortstatehash_statemeta"].clone(),
		};

		let service = Self {
			db,
			services: args.services.clone(),
			#[cfg(test)]
			current_park: Park::default(),
			#[cfg(test)]
			meta_read: Fault::default(),
			#[cfg(test)]
			next_position: AtomicU64::new(0),
			#[cfg(test)]
			prev_row: Fault::default(),
			#[cfg(test)]
			tail_read: Fault::default(),
		};

		Ok(Arc::new(service))
	}

	fn name(&self) -> &str { make_name(module_path!()) }
}
