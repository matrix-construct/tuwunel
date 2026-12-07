use std::time::Duration;

use tokio::time::timeout;

/// Reports whether `future` is still pending after running for `wait`.
///
/// The future is dropped when the time runs out, so pass a pinned borrow
/// (`future.as_mut()`) to keep it alive. After `true` the borrowed future can
/// still be awaited to completion; `false` means it has already completed.
pub async fn pending_after<F: Future>(wait: Duration, future: F) -> bool {
	timeout(wait, future).await.is_err()
}
