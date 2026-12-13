#[cfg(test)]
mod tests;

use std::time::Duration;

use futures::TryFutureExt;
use tokio::time::timeout;

use crate::{Result, err};

/// Resolve to `future`'s output or an error carrying `missed` on timeout.
///
/// The deadline starts at the call and a timeout drops `future`.
/// The returned future is `Send` exactly when `future` is.
pub fn within<F: Future>(
	deadline: Duration,
	future: F,
	missed: &str,
) -> impl Future<Output = Result<F::Output>> {
	timeout(deadline, future).map_err(move |_| err!("{missed}"))
}
