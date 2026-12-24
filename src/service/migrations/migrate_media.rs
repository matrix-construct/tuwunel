use tuwunel_core::Result;

use super::{SHA256_MEDIA, conduit::migrate_conduit_media, marker_present, until_finished};
use crate::{
	Services,
	media::migrations::{checkup_sha256_media, migrate_sha256_media},
};

/// Imports a Conduit database's content-addressed media into tuwunel's
/// key-addressed store when it is present and not yet imported.
///
/// Otherwise runs the key-addressed media migrations. Either pass runs again on
/// a later boot while it finds none of its files.
pub(super) async fn migrate_media(services: &Services) -> Result {
	services.server.check_running()?;

	let progress = &services.server.progress;

	if marker_present(services, SHA256_MEDIA).await? {
		if services.server.config.media.startup_check {
			progress.begin("checkup_sha256_media");
			checkup_sha256_media(services).await?;
		}

		return Ok(());
	}

	// The foreign CF persists, so the marker (not its presence) is the latch.
	until_finished(services, SHA256_MEDIA, async |services: &Services| {
		if let Some(metadata) = services
			.db
			.open_cf("servernamemediaid_metadata")?
		{
			progress.begin("migrate_conduit_media");

			return migrate_conduit_media(services, &metadata).await;
		}

		progress.begin("migrate_sha256_media");
		migrate_sha256_media(services).await
	})
	.await
}
