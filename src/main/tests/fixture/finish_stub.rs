use tuwunel_core::Result;

use super::stub::Stub;

/// Report a completed listener's failure before dropping the guard.
///
/// Dropping the guard aborts a pending listener without waiting for it.
pub(super) fn finish(mut stub: Stub, outcome: Result) -> Result {
	if let Some(done) = stub.try_join_next() {
		done??;
	}

	outcome
}
