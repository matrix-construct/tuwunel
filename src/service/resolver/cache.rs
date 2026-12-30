use std::{
	net::IpAddr,
	sync::Arc,
	time::{Duration, SystemTime},
};

use futures::{Stream, StreamExt, future::join};
use ruma::ServerName;
use serde::{Deserialize, Serialize};
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	at, err, implement,
	utils::{
		math::Expected,
		rand,
		stream::{ReadyExt, TryIgnore},
		time::timepoint_from_now,
	},
};
use tuwunel_database::{Cbor, Deserialized, Map, deserialize_from_slice};

use super::{DestString, FedDest, actual::ActualDest};

pub struct Cache {
	destinations: Arc<Map>,
	overrides: Arc<Map>,
}

/// A server name's discovered federation destination, cached until `expire`.
///
/// The route kind (`srv`) and `since` have no serde default on purpose: rows
/// written before them fail to decode, so their destination is rediscovered
/// rather than guessed. Such a row's `host` also carries a port the name lacks,
/// which the `Host` header must not.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedDest {
	/// Authority federation requests are addressed to, with its port.
	pub dest: FedDest,

	/// The server name or its well-known delegate, as written.
	pub host: DestString,

	/// When the entry lapses and the destination is discovered again.
	pub expire: SystemTime,

	/// When the route was last worked out in full.
	pub since: SystemTime,

	/// Whether destination discovery selected an SRV route.
	pub srv: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedOverride {
	pub ips: IpAddrs,
	pub port: u16,
	pub expire: SystemTime,
	pub overriding: Option<DestString>,
}

pub type IpAddrs = ArrayVec<IpAddr, MAX_IPS>;
pub(crate) const MAX_IPS: usize = 3;

// Below the first, a busy peer is looked up all the time; the second is what the
// specification recommends at most.
pub(super) const MIN_LIFETIME: Duration = Duration::from_mins(5);
pub(super) const MAX_LIFETIME: Duration = Duration::from_hours(48);

// The specification recommends keeping an error for an hour at most.
const MAX_RETRY: Duration = Duration::from_hours(1);

impl Cache {
	pub(super) fn new(args: &crate::Args<'_>) -> Arc<Self> {
		Arc::new(Self {
			destinations: args.db["servername_destination"].clone(),
			overrides: args.db["servername_override"].clone(),
		})
	}
}

#[implement(Cache)]
pub async fn clear(&self) { join(self.clear_destinations(), self.clear_overrides()).await; }

/// Clears the cached federation destinations.
///
/// A scan that fails is logged and leaves the destinations past it cached.
#[implement(Cache)]
pub async fn clear_destinations(&self) { self.destinations.clear_logged().await; }

/// Clears the cached address overrides.
///
/// A scan that fails is logged and leaves the overrides past it cached.
#[implement(Cache)]
pub async fn clear_overrides(&self) { self.overrides.clear_logged().await; }

#[implement(Cache)]
pub fn del_destination(&self, name: &ServerName) { self.destinations.remove(name); }

#[implement(Cache)]
pub fn del_override(&self, name: &str) { self.overrides.remove(name); }

#[implement(Cache)]
pub fn set_destination(&self, name: &ServerName, dest: &CachedDest) {
	self.destinations.raw_put(name, Cbor(dest));
}

#[implement(Cache)]
pub fn set_override(&self, name: &str, over: &CachedOverride) {
	self.overrides.raw_put(name, Cbor(over));
}

#[implement(Cache)]
#[must_use]
pub async fn has_destination(&self, destination: &ServerName) -> bool {
	self.get_destination(destination).await.is_ok()
}

/// Whether a valid override for `name` already points at `hostname`.
///
/// Only SRV routes write overrides, so a row that does not match is replaced
/// rather than reused.
#[implement(Cache)]
#[must_use]
pub async fn has_override(&self, name: &str, hostname: &str) -> bool {
	self.get_override(name)
		.await
		.is_ok_and(|cached| cached.covers(hostname))
}

/// Whether this override is valid and points at `hostname`.
///
/// A plain row (no `overriding`) is left by an older release and never matches.
#[implement(CachedOverride)]
#[inline]
#[must_use]
pub fn covers(&self, hostname: &str) -> bool {
	self.valid() && self.overriding.as_deref() == Some(hostname)
}

#[implement(Cache)]
pub async fn get_destination(&self, name: &ServerName) -> Result<CachedDest> {
	self.stored_destination(name)
		.await
		.into_iter()
		.find(CachedDest::valid)
		.ok_or_else(|| err!(Request(NotFound("Expired from cache"))))
}

/// The stored route of a destination, lapsed or not.
///
/// A lapsed one may still be kept while its server's site cannot be asked.
#[implement(Cache)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn stored_destination(&self, name: &ServerName) -> Result<CachedDest> {
	self.destinations
		.get(name)
		.await
		.deserialized::<Cbor<_>>()
		.map(at!(0))
}

#[implement(Cache)]
pub async fn get_override(&self, name: &str) -> Result<CachedOverride> {
	self.overrides
		.get(name)
		.await
		.deserialized::<Cbor<_>>()
		.map(at!(0))
}

/// Every stored route, lapsed or not.
///
/// Rows of an older version do not decode, and are passed over.
#[implement(Cache)]
pub fn destinations(&self) -> impl Stream<Item = (&ServerName, CachedDest)> + Send + '_ {
	self.destinations
		.raw_stream()
		.ignore_err()
		.ready_filter_map(|(name, dest)| {
			let name = deserialize_from_slice(name).ok()?;
			let Cbor(dest) = deserialize_from_slice(dest).ok()?;

			Some((name, dest))
		})
}

#[implement(Cache)]
pub fn overrides(&self) -> impl Stream<Item = (&ServerName, CachedOverride)> + Send + '_ {
	self.overrides
		.stream()
		.ignore_err()
		.map(|item: (&ServerName, Cbor<_>)| (item.0, item.1.0))
}

#[implement(CachedDest)]
pub(super) fn new(actual: ActualDest, expire: SystemTime) -> Self {
	let ActualDest { dest, host, srv } = actual;

	Self {
		dest,
		host,
		expire,
		since: SystemTime::now(),
		srv,
	}
}

/// This route until its well-known file is to be asked for again.
///
/// The wait grows with the time since the route was worked out, so repeated
/// failures back off. A route worked out too long ago is not kept.
#[implement(CachedDest)]
pub(super) fn kept(self) -> Option<Self> {
	let age = self.since.elapsed().unwrap_or_default();
	let end = self.since.checked_add(MAX_LIFETIME)?;
	let expire = timepoint_from_now(retry_after(age))
		.ok()?
		.min(end);

	Some(Self { expire, ..self }).filter(Self::valid)
}

pub(super) fn retry_after(age: Duration) -> Duration { age.clamp(MIN_LIFETIME, MAX_RETRY) }

impl CachedDest {
	#[inline]
	#[must_use]
	pub fn valid(&self) -> bool { self.expire > SystemTime::now() }

	#[must_use]
	pub(crate) fn default_expire() -> SystemTime {
		rand::time_from_now_secs(60 * 60 * 18..60 * 60 * 36)
	}

	#[inline]
	#[must_use]
	pub fn size(&self) -> usize {
		self.dest
			.size()
			.expected_add(self.host.len())
			.expected_add(size_of_val(&self.expire))
			.expected_add(size_of_val(&self.since))
			.expected_add(size_of_val(&self.srv))
	}
}

impl CachedOverride {
	#[inline]
	#[must_use]
	pub fn valid(&self) -> bool { self.expire > SystemTime::now() }

	#[must_use]
	pub(crate) fn default_expire() -> SystemTime {
		rand::time_from_now_secs(60 * 60 * 6..60 * 60 * 12)
	}

	#[inline]
	#[must_use]
	pub fn size(&self) -> usize { size_of_val(self) }
}
