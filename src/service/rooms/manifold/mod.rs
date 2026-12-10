//! Room state kept as versioned cells.
//!
//! A cell is an event type and state key, and a version of a room's state
//! records only the cells it changes. The main map holds each cell's values
//! along a room's chain of versions and the side map those of versions that
//! branch from it; the index map holds the cells each version changed, and the
//! meta map where each state hash sits among them.

pub mod index;
pub mod key;
pub mod meta;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;

use tuwunel_core::Result;
use tuwunel_database::Map;

use crate::{Args, service::make_name};

/// Holds room state as versioned cells over four maps.
///
/// Building the service binds the four column families by name.
pub struct Service {
	#[cfg_attr(not(test), expect(dead_code))] // nothing reads the maps yet
	db: Data,
}

#[cfg_attr(not(test), expect(dead_code))] // nothing reads the maps yet
struct Data {
	roomcellposition_shorteventid: Arc<Map>,
	roomgroupcellposition_shorteventid: Arc<Map>,
	roomposition_changedcells: Arc<Map>,
	shortstatehash_statemeta: Arc<Map>,
}

impl crate::Service for Service {
	fn build(args: &Args<'_>) -> Result<Arc<Self>> {
		let db = Data {
			roomcellposition_shorteventid: args.db["roomcellposition_shorteventid"].clone(),
			roomgroupcellposition_shorteventid: args.db["roomgroupcellposition_shorteventid"]
				.clone(),
			roomposition_changedcells: args.db["roomposition_changedcells"].clone(),
			shortstatehash_statemeta: args.db["shortstatehash_statemeta"].clone(),
		};

		Ok(Arc::new(Self { db }))
	}

	fn name(&self) -> &str { make_name(module_path!()) }
}
