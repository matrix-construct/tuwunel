#![cfg(test)]

use tuwunel_core::{Result, err, ruma::OwnedServerName};
use tuwunel_service::federation::{Classification, ShouldAttempt};

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

/// Regression guard for the peer-status backoff scan. `should_attempt`
/// prefix-scans a server's failure rows to compute the verdict; a mis-seeded
/// seek yields an empty scan and returns `Yes`, silently disabling all backoff.
/// A peer that just failed must instead report `No`.
#[test]
fn should_attempt_backs_off_after_failure() -> Result {
	maintain("peer-status-should-attempt", [], async |services| {
		let peer: OwnedServerName = "fail.example.com"
			.try_into()
			.expect("valid server name");

		services
			.federation
			.record_failure(&peer, Classification::Transient);

		let verdict = services.federation.should_attempt(&peer).await;

		matches!(verdict, ShouldAttempt::No { .. })
			.then_some(())
			.ok_or_else(|| {
				err!("should_attempt returned {verdict:?} after a failure; backoff not applied")
			})
	})
}
