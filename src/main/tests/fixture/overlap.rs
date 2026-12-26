//! Copies of one to-device request, overlapped while the first one delivers.
//!
//! Only a binary declaring it by path compiles it, next to the wait fixture, so
//! the boot fixture's other binaries stay free of its dead code.

use futures::future::join3;
use tokio::time::sleep;
use tuwunel_service::Services;

use super::wait::{WAIT, waiting};

/// Drives copies of one request that a held lock should keep apart.
///
/// The copies must all wait for `held`, or the result is `None`. Then the lock is
/// released while no delivery can finish: each reads the appservice
/// registrations, and a queued writer keeps new readers out. A copy that passes
/// its lookup meanwhile delivers too, so the caller counts what arrived.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn overlapped<Copies, Held>(
	services: &Services,
	copies: Copies,
	held: Held,
) -> Option<Copies::Output>
where
	Copies: Future + Unpin,
{
	let copies = waiting(copies).await?;
	let reading = services.appservice.read().await;
	let writer = services
		.appservice
		.unregister_appservice("overlap-test-none");

	let release = async {
		drop(held);
		sleep(WAIT).await;
		drop(reading);
	};

	// Polled in this order, so the writer is queued before the lock is released.
	let (_, (), outputs) = join3(writer, release, copies).await;

	Some(outputs)
}
