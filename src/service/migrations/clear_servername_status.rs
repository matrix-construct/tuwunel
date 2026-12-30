use tuwunel_core::{Result, warn};

use super::{CLEAR_SERVERNAME_STATUS, clear::clear_derived};
use crate::Services;

/// Clears the ephemeral peer-status reachability rows once.
///
/// This prevents the new span-based backoff fold from misreading v1.8.1's
/// per-bucket failure rows.
pub(super) async fn clear_servername_status(services: &Services) -> Result {
	warn!("Clearing federation peer-status reachability rows");

	clear_derived(services, "servername_status", CLEAR_SERVERNAME_STATUS).await
}
