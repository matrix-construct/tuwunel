//! The short event ids the state manifold's cells hold, read as a reference
//! census reads them.
//!
//! Once a database's state has migrated, nothing writes its legacy snapshots
//! any more, so an id that later state names stands in the cells alone.

use futures::TryStreamExt;
use tuwunel_core::{
	Result, implement,
	utils::{IterStream, TryReadyExt},
};

use super::{References, aliases};
use crate::{
	Services,
	integrity::{ScanExt, short_ids::identity::Identities},
};

/// Takes the reference census of a database whose state has migrated.
///
/// The event aliases the state manifold's cells name take the place of those
/// the legacy snapshots name. No cell names a short state key, so the state key
/// half stays incomplete, which withholds the cleanup of that family.
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "the repair takes it once the state migration's marker is present"
	)
)]
#[implement(References)]
pub(crate) async fn cell_census(services: &Services, identities: &Identities) -> Result<Self> {
	let aliases = aliases(&identities.events);
	let references = Self {
		statekey_complete: false,
		..Self::unscanned()
	};

	if aliases.is_empty() {
		return Ok(references);
	}

	// An empty value is a cell absent at its version.
	["roomcellposition_shorteventid", "roomgroupcellposition_shorteventid"]
		.try_stream()
		.map_ok(|map| services.db[map].raw_scan())
		.try_flatten()
		.scanned(&services.server)
		.ready_try_filter(|(_, value)| !value.is_empty())
		.ready_try_fold(references, |mut references, (_, value)| {
			references.retain_event(&aliases, value);

			Ok(references)
		})
		.await?
		.beyond_state(services, &aliases)
		.await
}
