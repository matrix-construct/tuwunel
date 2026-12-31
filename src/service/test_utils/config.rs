//! Configures a test server, before it starts or while it runs.
//!
//! The integration tests' boot fixture carries the same [`amend`] because
//! this crate's test items are unavailable to other crates.

use std::sync::Arc;

use tuwunel_core::{Config, Result, config::Figment};

use crate::Services;

/// Configures a server that creates no admin room.
///
/// The store then holds the state its test wrote and no other.
pub(crate) fn without_admin_room() -> Figment {
	Figment::new().merge(("admin.room.create", false))
}

/// Publishes a changed copy of the active configuration.
///
/// The copy must pass the reload checks before it takes effect. The caller
/// gets the previous configuration back so it can restore it.
pub(crate) fn amend<Change>(services: &Services, change: Change) -> Result<Arc<Config>>
where
	Change: FnOnce(Config) -> Config,
{
	let current = Config::clone(&services.server.config);

	services.config.replace(change(current))
}
