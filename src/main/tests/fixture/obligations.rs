//! Waits for post-commit room obligations to drain.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use std::time::Duration;

use tokio::time::{sleep, timeout};
use tuwunel_service::Services;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Waits until the outstanding and parked obligation maps are empty.
///
/// A run deletes its record in the write holding its results, so once the
/// maps are empty every record that ran has committed its results.
///
/// # Panics
///
/// When records remain after [`DRAIN_TIMEOUT`].
pub(crate) async fn drained(services: &Services) {
	let records = &services.db["roomeffectpdu_obligation"];
	let parked = &services.db["roomeffectpdu_parked"];
	let pending = async || records.count().await > 0 || parked.count().await > 0;
	let drain = async {
		while pending().await {
			sleep(POLL_INTERVAL).await;
		}
	};

	timeout(DRAIN_TIMEOUT, drain)
		.await
		.expect("every record runs in time");
}
