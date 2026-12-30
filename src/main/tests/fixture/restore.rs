//! Undoes a change to the configuration of a running test server.
//!
//! Only a binary declaring it by path compiles it, so binaries that change the
//! configuration for good stay free of its dead code.

use tuwunel_core::{Config, Result};
use tuwunel_service::Services;

/// Publishes the configuration that `amend` handed back.
///
/// `amend` already passed the same reload checks, so this fails only when
/// undoing the change is itself refused.
pub(crate) fn restore(services: &Services, original: &Config) -> Result {
	services
		.config
		.replace(Config::clone(original))
		.map(drop)
}
