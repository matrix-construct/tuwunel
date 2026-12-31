//! Token-bucket rate limits.
//!
//! A bucket starts with a full burst, gives up one token for each request and
//! refills at a steady rate. An empty bucket refuses and states the wait for its
//! next token. Buckets live in memory, so after a restart every key starts with a
//! full burst.

use std::{
	borrow::Borrow,
	collections::HashMap,
	hash::Hash,
	sync::Mutex,
	time::{Duration, Instant},
};

use super::{implement, time::until_token};
use crate::{Error, Result};

/// Token buckets by key, at most `CAP` of them.
///
/// A full table makes room for a new key by dropping every bucket that has
/// refilled or, if none has, the one used longest ago. The key of a dropped
/// bucket starts again with a full burst, so a table that must keep limiting
/// the keys it holds needs another policy.
#[derive(Debug)]
pub struct TokenBuckets<K, const CAP: usize = 65_536> {
	buckets: Mutex<Buckets<K>>,
}

/// One key's tokens, as its last request left them.
///
/// The limit is not stored, so a changed one applies from the next request.
#[derive(Clone, Copy, Debug)]
pub struct TokenBucket {
	last: Instant,
	tokens: f64,
}

/// Refill rate and burst size of a token bucket.
///
/// A zero burst, or a rate that is not a positive finite number, turns the limit
/// off rather than making a bucket that never refills.
#[derive(Clone, Copy, Debug)]
pub struct Limit {
	/// Tokens gained each second.
	pub rate: f64,

	/// Tokens a full bucket holds.
	pub burst: u32,
}

type Buckets<K> = HashMap<K, TokenBucket>;

#[cfg(test)]
mod tests;

impl Limit {
	/// A limit that refuses nothing.
	///
	/// It stores nothing either, and leaves the buckets of an earlier limit alone.
	pub const OFF: Self = Self { rate: 0.0, burst: 0 };
}

impl<K, const CAP: usize> Default for TokenBuckets<K, CAP> {
	fn default() -> Self { Self { buckets: Mutex::default() } }
}

/// Takes one token from the bucket of `key`.
///
/// If `key` has no bucket, `make_key` gives the owned key that a full one is
/// stored under. An empty bucket refuses with an
/// `M_LIMIT_EXCEEDED` error that carries `refusal` and the wait for the next
/// token. A limit that is off neither refuses nor stores anything.
#[implement(
	TokenBuckets,
	generics = "<K, const CAP: usize>",
	params = "<K, CAP>"
)]
pub fn check<Q, MakeKey>(
	&self,
	key: &Q,
	make_key: MakeKey,
	limit: Limit,
	refusal: &'static str,
) -> Result
where
	K: Borrow<Q> + Clone + Eq + Hash,
	Q: Eq + Hash + ?Sized,
	MakeKey: FnOnce() -> K,
{
	self.check_at(key, make_key, limit, refusal, Instant::now())
}

#[implement(
	TokenBuckets,
	generics = "<K, const CAP: usize>",
	params = "<K, CAP>"
)]
fn check_at<Q, MakeKey>(
	&self,
	key: &Q,
	make_key: MakeKey,
	limit: Limit,
	refusal: &'static str,
	now: Instant,
) -> Result
where
	K: Borrow<Q> + Clone + Eq + Hash,
	Q: Eq + Hash + ?Sized,
	MakeKey: FnOnce() -> K,
{
	const { assert!(CAP > 0, "a table holds at least one bucket") };

	if !limit.enabled() {
		return Ok(());
	}

	let mut buckets = self.buckets.lock()?;

	if let Some(bucket) = buckets.get_mut(key) {
		return bucket
			.debit(limit, now)
			.map_err(|wait| Error::limit_exceeded(wait, refusal));
	}

	if buckets.len() >= CAP {
		make_room(&mut buckets, CAP, limit, now);
	}

	buckets.insert(make_key(), TokenBucket::opened(limit, now));

	Ok(())
}

/// Whether the limit applies at all.
///
/// [`TokenBuckets::check`] lets every request pass while it does not. A caller
/// that keeps its own buckets asks before it touches one.
#[implement(Limit)]
#[must_use]
pub fn enabled(self) -> bool { self.burst > 0 && self.rate > 0.0 && self.rate.is_finite() }

/// Takes one token, or returns the wait until there is one.
///
/// The limit must be enabled. A refusal leaves the bucket as it was, so retrying
/// early does not lengthen the wait.
#[implement(TokenBucket)]
pub fn debit(&mut self, limit: Limit, now: Instant) -> Result<(), Duration> {
	let level = self.level(limit, now);

	if level < 1.0 {
		return Err(until_token(limit.rate, level));
	}

	self.settle(level - 1.0, now);

	Ok(())
}

#[implement(TokenBucket)]
fn level(&self, limit: Limit, now: Instant) -> f64 {
	now.saturating_duration_since(self.last)
		.as_secs_f64()
		.mul_add(limit.rate, self.tokens)
		.min(limit.burst())
}

#[implement(Limit)]
fn burst(self) -> f64 { f64::from(self.burst) }

/// Stores the tokens left at `now`.
///
/// A request that waited for the table can carry an earlier time than the one
/// served before it. Moving the clock back would refill the same moment twice.
#[implement(TokenBucket)]
fn settle(&mut self, tokens: f64, now: Instant) {
	*self = Self { last: self.last.max(now), tokens };
}

fn make_room<K>(buckets: &mut Buckets<K>, cap: usize, limit: Limit, now: Instant)
where
	K: Clone + Eq + Hash,
{
	buckets.retain(|_, bucket| !bucket.is_full(limit, now));

	if buckets.len() < cap {
		return;
	}

	let oldest = buckets
		.iter()
		.min_by_key(|(_, bucket)| bucket.last)
		.map(|(key, _)| key.clone());

	if let Some(oldest) = oldest {
		buckets.remove(&oldest);
	}
}

/// Whether the bucket holds its whole burst again.
///
/// A full bucket carries no information, and dropping it changes no answer.
#[implement(TokenBucket)]
#[must_use]
pub fn is_full(&self, limit: Limit, now: Instant) -> bool {
	self.level(limit, now) >= limit.burst()
}

/// A full bucket whose first token has just been taken.
///
/// The limit must be enabled, since one that is off has no token to give.
#[implement(TokenBucket)]
#[must_use]
pub fn opened(limit: Limit, now: Instant) -> Self {
	Self { last: now, tokens: limit.burst() - 1.0 }
}

/// Gives one token back, never past the burst.
///
/// The token is added to what the bucket holds at `now`, so the refill since its
/// last request still counts.
#[implement(TokenBucket)]
pub fn credit(&mut self, limit: Limit, now: Instant) {
	let credited = self.level(limit, now) + 1.0;

	self.settle(credited.min(limit.burst()), now);
}
