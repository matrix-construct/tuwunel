//! Verification-request limits keyed by source and destination.
//!
//! Separate token buckets protect the client-address and target-address axes.
//! Their state is process-local, bounded in size, and reset when the service
//! restarts.

use std::net::IpAddr;

use tuwunel_core::{Result, implement, utils::token_bucket::Limit};

use super::EmailKey;
use crate::login_ratelimit::address_key;

/// Allowance of each requestToken bucket.
///
/// The burst absorbs a real client's retries, and the slow refill bounds a
/// sustained spray.
const LIMIT: Limit = Limit { rate: 0.2, burst: 5 };

const REFUSED: &str = "Too many requests.";

#[cfg(test)]
mod tests;

/// Applies the verification-request limit for one client address.
///
/// This axis bounds one source attempting many target addresses, so the
/// address must come from the rate-limit source (the configured
/// `http.ip_source`, else the TCP peer), never a header the client chose. A
/// loopback peer with no header source configured may stand for every client
/// of a local proxy and is not limited here; the target-address axis still
/// applies. IPv6 clients in one /64 share an allowance. An exhausted bucket's
/// error names the wait for its next token.
#[implement(super::Service)]
pub fn check_ip_rate_limit(&self, client: IpAddr) -> Result {
	if !self.ip_source.identifies_client(client) {
		return Ok(());
	}

	let client = address_key(client);

	self.ip_ratelimiter
		.check(&client, || client, LIMIT, REFUSED)
}

/// Applies the verification-request limit for one target address.
///
/// This axis bounds many sources attempting the same exact address key.
/// An exhausted bucket's error names the wait for its next token.
#[implement(super::Service)]
pub fn check_address_rate_limit(&self, address: &str) -> Result {
	self.address_ratelimiter
		.check(address, || EmailKey::from(address), LIMIT, REFUSED)
}
