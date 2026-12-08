//! Migration marker reads shared by the boot tests that stamp or clear one.
//!
//! A database keeps its markers in `global` until they are namespaced and in
//! `stepid_marker` after. These tests are about the steps, not the storage, so
//! a stamp in either counts.

use tuwunel_core::{Result, result::NotFound};
use tuwunel_service::Services;

/// Whether a migration step's marker is stamped in either storage.
///
/// `false` means neither column holds the name; a failed read of either
/// propagates.
pub(crate) async fn stamped(services: &Services, name: &str) -> Result<bool> {
	Ok(stamped_in(services, "global", name).await?
		|| stamped_in(services, "stepid_marker", name).await?)
}

async fn stamped_in(services: &Services, column: &str, name: &str) -> Result<bool> {
	services.db[column]
		.get(name)
		.await
		.present()
		.map(|stamp| stamp.is_some())
}
