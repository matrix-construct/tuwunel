//! Verification-request limits keyed by source and destination.
//!
//! Separate token buckets protect the client-address and target-address axes.
//! Their state is process-local, bounded in size, and reset when the service
//! restarts.

use std::{borrow::Borrow, hash::Hash, net::IpAddr, time::Instant};

use tuwunel_core::{Error, Result, implement, utils::time::until_token};

use super::{EmailKey, Ratelimiter};
use crate::login_ratelimit::address_key;

/// Refills per second on each requestToken bucket; a generous burst absorbs a
/// real client's retries while bounding sustained spray.
const RC_PER_SECOND: f64 = 0.2;
const RC_BURST: f64 = 5.0;

/// Cap on each bucket table; fully refilled buckets are pruned past it so a
/// spray cannot grow the table without bound.
const RATELIMIT_MAP_CAP: usize = 1 << 16;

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

	check_bucket(&self.ip_ratelimiter, &client, || client, RC_PER_SECOND, RC_BURST)
}

/// Applies the verification-request limit for one target address.
///
/// This axis bounds many sources attempting the same exact address key.
/// An exhausted bucket's error names the wait for its next token.
#[implement(super::Service)]
pub fn check_address_rate_limit(&self, address: &str) -> Result {
	check_bucket(
		&self.address_ratelimiter,
		address,
		|| EmailKey::from(address),
		RC_PER_SECOND,
		RC_BURST,
	)
}

/// Takes one request from the bucket of `key`.
///
/// A key without a bucket gets a full one under the owned key `make_key` returns.
/// An empty bucket refuses, with an error that names the wait for its next token.
pub(crate) fn check_bucket<K, Q>(
	table: &Ratelimiter<K>,
	key: &Q,
	make_key: impl FnOnce() -> K,
	rate: f64,
	burst: f64,
) -> Result
where
	K: Borrow<Q> + Clone + Eq + Hash,
	Q: Eq + Hash + ?Sized,
{
	check_bucket_at(table, key, make_key, rate, burst, Instant::now(), RATELIMIT_MAP_CAP)
}

fn check_bucket_at<K, Q>(
	table: &Ratelimiter<K>,
	key: &Q,
	make_key: impl FnOnce() -> K,
	rate: f64,
	burst: f64,
	now: Instant,
	cap: usize,
) -> Result
where
	K: Borrow<Q> + Clone + Eq + Hash,
	Q: Eq + Hash + ?Sized,
{
	let mut buckets = table.lock()?;
	debug_assert!(cap > 0, "rate-limit table cap must be positive");
	debug_assert!(buckets.len() <= cap, "rate-limit table exceeded its cap");

	if let Some(bucket) = buckets.get_mut(key) {
		return debit_bucket(bucket, rate, burst, now);
	}

	if buckets.len() >= cap {
		let mut oldest = None;

		buckets.retain(|key, bucket| {
			let (last, toks) = *bucket;
			let refilled = now
				.duration_since(last)
				.as_secs_f64()
				.mul_add(rate, toks);

			let retain = refilled < burst;

			if retain
				&& oldest
					.as_ref()
					.is_none_or(|(_, oldest_at)| last < *oldest_at)
			{
				oldest = Some((key.clone(), last));
			}

			retain
		});

		if buckets.len() >= cap
			&& let Some((oldest, _)) = oldest
		{
			buckets.remove::<K>(&oldest);
		}
	}

	let bucket = buckets
		.entry(make_key())
		.or_insert_with(|| (now, burst));

	debit_bucket(bucket, rate, burst, now)
}

fn debit_bucket(bucket: &mut (Instant, f64), rate: f64, burst: f64, now: Instant) -> Result {
	let (last_time, tokens) = bucket;
	let new_tokens = now
		.duration_since(*last_time)
		.as_secs_f64()
		.mul_add(rate, *tokens)
		.min(burst);

	if new_tokens < 1.0 {
		let wait = until_token(rate, new_tokens);

		return Err(Error::limit_exceeded(wait, "Too many requests."));
	}

	*last_time = now;
	*tokens = new_tokens - 1.0;

	Ok(())
}
