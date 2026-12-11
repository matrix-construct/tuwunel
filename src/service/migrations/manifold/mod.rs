//! Moves each room's state from the legacy compressed snapshots into the state
//! manifold's maps.
//!
//! The census reads every snapshot reference and files each referenced snapshot
//! under the room its root layer's create event names; the legacy reader gives
//! each snapshot's state as manifold cells, and the builder writes each room's
//! versions into a sink.

pub mod build;
pub mod census;
pub mod estimate;
pub mod legacy;
pub mod sink;
#[cfg(test)]
mod tests;

use std::ops::Not;

use futures::{TryFutureExt, future::try_join3};
use tuwunel_core::{Err, Result, utils::BoolExt};

use self::legacy::{SHORTSTATEKEY, STATEDIFF, STATEKEY};
use super::markers::{Class, Marker, Storage, present as stamped, storage as marker_storage};
use crate::Services;

/// The state migration's marker.
///
/// It is incompatible, so a release before the migration refuses a database
/// carrying it.
pub(crate) const MARKER: &Marker = &Marker::new("migrate_state_manifold", Class::Incompatible);

/// The legacy state columns the migration reads: the snapshots and both
/// dictionaries.
const REQUIRED: [&str; 3] = [STATEDIFF, STATEKEY, SHORTSTATEKEY];

/// The legacy state columns every start must find, the digests last, which the
/// migration never reads.
const SOURCES: [&str; 4] = [STATEDIFF, STATEKEY, SHORTSTATEKEY, DIGESTS];

const DIGESTS: &str = "statehash_shortstatehash";

const POINTERS: &str = "roomid_shortstatehash";

/// Refuses a database that lost a legacy state column before its state
/// migrated, or that lost its markers after it migrated.
///
/// A column this start did not find before it opened or repaired the database
/// was lost whole. A required column holding no row while a room points at a
/// state was lost, whatever the open found. Either way startup ends here,
/// before the migration runs, rather than publish rooms without their state.
///
/// # Errors
///
/// When a column was lost, when the markers are namespaced without this step's,
/// or when reading a marker or a column fails.
pub async fn backstop(services: &Services) -> Result {
	let db = &services.db;

	if stamped(db, MARKER).await? {
		return Ok(());
	}

	if marker_storage(db).await? == Storage::Namespace {
		return Err!(Database(
			"This database's migration markers are namespaced, but the state migration's marker \
			 {MARKER} is missing, so its marker column was lost or damaged. Restore the \
			 database from a backup; the state migration has not run on this start."
		));
	}

	let listed = SOURCES.map(|name| db.engine.existed_before_open(name));

	if let Some(name) = missing(SOURCES, listed) {
		return refusal(name);
	}

	if !has_row(services, POINTERS).await? {
		return Ok(());
	}

	let (statediff, statekey, shortstatekey) = try_join3(
		has_row(services, STATEDIFF),
		has_row(services, STATEKEY),
		has_row(services, SHORTSTATEKEY),
	)
	.await?;

	missing(REQUIRED, [statediff, statekey, shortstatekey]).map_or(Ok(()), refusal)
}

fn missing<const N: usize>(names: [&'static str; N], found: [bool; N]) -> Option<&'static str> {
	names
		.into_iter()
		.zip(found)
		.find_map(|(name, found)| found.is_false().then_some(name))
}

fn refusal(name: &str) -> Result {
	Err!(Database(
		"The legacy state column {name} was lost before this database's state migrated. Restore \
		 the database from a backup taken before the loss; the state migration has not run."
	))
}

/// Reports whether a column holds a row.
///
/// An absent column holds none; a failed read is returned.
pub(super) async fn has_row(services: &Services, name: &str) -> Result<bool> {
	let Some(map) = services.db.open_cf(name)? else {
		return Ok(false);
	};

	map.is_empty().map_ok(Not::not).await
}
