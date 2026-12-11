//! Helpers the migration's tests share.

use tuwunel_core::config::Figment;

/// Builds a fixture config with no admin room.
///
/// The admin room's legacy state would join every census a test takes.
pub(super) fn config() -> Figment { Figment::new().merge(("admin.room.create", false)) }
