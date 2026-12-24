//! The to-device inbox of a local device, for the tests that count what it
//! holds.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use futures::StreamExt;
use tuwunel_core::ruma::{DeviceId, UserId};
use tuwunel_service::Services;

/// Counts the to-device events stored for one device.
///
/// The device need not exist, so a row stored for a made-up one is counted.
pub(crate) async fn stored(services: &Services, user_id: &UserId, device_id: &DeviceId) -> usize {
	services
		.users
		.get_to_device_events(user_id, device_id, None, None)
		.count()
		.await
}
