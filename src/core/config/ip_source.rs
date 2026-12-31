//! Defines sources for trusted client IP extraction.
//!
//! [`IpSource`] enumerates the TCP peer address and supported forwarding
//! headers. The default uses the TCP peer address without trusting a proxy.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::Deserialize;

use crate::{
	Result, implement,
	utils::token_bucket::{Limit, TokenBuckets},
};

/// Selects the source used to determine the connecting client's IP
/// address.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum IpSource {
	/// TCP peer address. Safe default; no proxy required.
	#[default]
	ConnectInfo,

	/// Rightmost value of `X-Forwarded-For`.
	RightmostXForwardedFor,

	/// Rightmost value of RFC 7239 `Forwarded`.
	RightmostForwarded,

	/// `X-Real-IP` header (nginx).
	XRealIp,

	/// `CF-Connecting-IP` (Cloudflare / cloudflared).
	CfConnectingIp,

	/// `True-Client-IP` (Akamai, Cloudflare Enterprise).
	TrueClientIp,

	/// `Fly-Client-IP` (Fly.io).
	FlyClientIp,

	/// `CloudFront-Viewer-Address` (AWS CloudFront).
	#[serde(rename = "cloudfront_viewer_address")]
	CloudFrontViewerAddress,
}

/// The stand-in peer address the Unix listener reports for every client.
///
/// It is loopback so that socket clients take the loopback-peer rules: the
/// general client IP extractor bypasses a configured source for them, and
/// [`IpSource::identifies_client`] exempts them from the per-address password
/// limit.
pub const UNIX_SOCKET_PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// Takes one token from the bucket of a client address read from this source.
///
/// A loopback TCP peer is not limited: it may stand for every client of a local
/// proxy, and one of them could spend the allowance of all. [`address_key`] says
/// which addresses share a bucket, and [`TokenBuckets::check`] what a refusal
/// carries.
#[implement(IpSource)]
pub fn check_client<const CAP: usize>(
	self,
	buckets: &TokenBuckets<IpAddr, CAP>,
	client: IpAddr,
	limit: Limit,
	refusal: &'static str,
) -> Result {
	if !self.identifies_client(client) {
		return Ok(());
	}

	let key = address_key(client);

	buckets.check(&key, || key, limit, refusal)
}

/// Whether an address taken from this source identifies a single client.
///
/// A loopback TCP peer may be a local reverse proxy, the Unix listener's
/// [`UNIX_SOCKET_PEER`] or a local client, so it can stand for many clients at
/// once. A forwarding header names the client itself, loopback or not.
#[implement(IpSource)]
#[inline]
#[must_use]
pub fn identifies_client(self, address: IpAddr) -> bool {
	self.is_header() || !address.to_canonical().is_loopback()
}

/// Whether this source reads a forwarding header rather than the TCP peer.
///
/// Every variant but `ConnectInfo` reads a header, which only a trusted reverse
/// proxy can vouch for.
#[implement(IpSource)]
#[inline]
#[must_use]
pub fn is_header(self) -> bool { !matches!(self, Self::ConnectInfo) }

/// The identity of a client address for a limit counted per address.
///
/// An IPv4 address, mapped into IPv6 or not, stands for itself, and any other
/// IPv6 address for its /64, which one client commonly holds whole.
#[must_use]
pub fn address_key(address: IpAddr) -> IpAddr {
	match address.to_canonical() {
		| IpAddr::V4(address) => address.into(),
		| IpAddr::V6(address) => {
			let [a, b, c, d, ..] = address.segments();

			Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
		},
	}
}
