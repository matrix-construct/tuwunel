//! Clears the state maps the migration writes.

#[cfg(test)]
mod tests;

use futures::TryStreamExt;
use tuwunel_core::{Result, utils::IterStream};

use crate::{Services, migrations::clear::clear_column};

/// The state maps the migration writes.
const MAPS: [&str; 4] = [
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
	"shortstatehash_statemeta",
];

/// Clears every state map, so nothing an earlier attempt left survives.
///
/// Each map is checked empty after its clear is synced.
///
/// # Errors
///
/// When a read or a write fails, or a map still holds a row.
pub(super) async fn clear(services: &Services) -> Result {
	MAPS.into_iter()
		.try_stream()
		.try_for_each(|column| clear_column(services, column))
		.await
}
