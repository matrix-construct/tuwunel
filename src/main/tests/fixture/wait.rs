//! Whether a request stays pending, as one waiting on a lock does.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use std::{pin::pin, time::Duration};

use futures::future::{Either, select};
use tokio::time::sleep;

/// How long a request must stay pending to count as waiting.
pub(crate) const WAIT: Duration = Duration::from_secs(2);

/// Polls a request for a while.
///
/// It is handed back when still pending, as a request waiting on a lock is.
pub(crate) async fn waiting<F>(request: F) -> Option<F>
where
	F: Future + Unpin,
{
	match select(request, pin!(sleep(WAIT))).await {
		| Either::Left(_) => None,
		| Either::Right(((), request)) => Some(request),
	}
}
