//! Changes the configuration of a running test server.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use std::sync::Arc;

use tuwunel_core::{Config, Result};
use tuwunel_service::Services;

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
