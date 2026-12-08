use tuwunel_core::Result;

use super::{
	IMPORTED_CONDUIT_KNOCKS, conduit::migrate_conduit_knocks, markers::stamp as stamp_marker,
	pending,
};
use crate::Services;

/// Imports a Conduit database's pending knocks once.
///
/// Gated on its own marker and the source column's presence, it runs only for a
/// Conduit database and
/// only the first time; a re-import would resurrect a knock the user later
/// resolved.
pub(super) async fn import_conduit_knocks(services: &Services) -> Result {
	services.server.check_running()?;

	let db = &services.db;

	if db.open_cf("roomuserid_knockcount")?.is_some()
		&& pending(services, IMPORTED_CONDUIT_KNOCKS).await?
	{
		migrate_conduit_knocks(services).await?;
		stamp_marker(db, IMPORTED_CONDUIT_KNOCKS).await?;
	}

	Ok(())
}
