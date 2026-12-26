//! Extracts the client IP address from request metadata.
//!
//! Configuring `http.ip_source` installs [`ConfiguredIpSource`] in request
//! extensions and selects its address source. Loopback peers and peers in
//! [`TrustedPeerSubnets`] instead use the insecure header scan and `ConnectInfo`
//! fallback, because locally connected appservices and containerized bridges on
//! trusted private networks, including Docker networks, cannot spoof their peer
//! address at the IP layer.
//! Without a configured source, that same fallback preserves the default
//! behavior, including the socket-address fallback needed by UNIX sockets.

use std::{
	fmt,
	net::{IpAddr, SocketAddr},
	sync::Arc,
};

use axum::extract::{ConnectInfo, FromRequestParts};
use http::{Extensions, HeaderMap, StatusCode, request::Parts};
use ipnet::IpNet;
use tuwunel_core::{Error, Result, config::IpSource, err};

/// Resolves the client IP address from request metadata.
///
/// Source selection and trusted-peer fallbacks follow the module's policy.
#[derive(Clone, Copy, Debug)]
pub struct ClientIp(
	/// Client IP address resolved from the request.
	pub IpAddr,
);

/// Resolves an address for authentication rate limits.
///
/// Uses the configured source without trusted-peer bypasses, or the socket peer
/// when no source is configured. Header sources require a protected listener and
/// a proxy that supplies the selected header reliably.
#[derive(Clone, Copy, Debug)]
pub struct RateLimitIp(
	/// Address used to partition authentication attempts.
	pub IpAddr,
);

/// Marks the explicitly configured client IP source.
///
/// Request extensions contain this wrapper only when an operator has set
/// `http.ip_source`.
#[derive(Clone, Copy, Debug)]
pub struct ConfiguredIpSource(pub IpSource);

/// Identifies trusted subnets whose TCP peers bypass secure IP extraction.
///
/// Their peers bypass `http.ip_source` in the same way loopback peers do.
/// Request extensions contain this wrapper only when the configured list is
/// non-empty.
#[derive(Clone, Debug)]
pub struct TrustedPeerSubnets(pub Arc<[IpNet]>);

impl<S> FromRequestParts<S> for ClientIp
where
	S: Sync,
{
	type Rejection = Error;

	async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self> {
		if let Some(&ConfiguredIpSource(source)) = parts.extensions.get::<ConfiguredIpSource>()
			&& !peer_is_trusted(&parts.extensions)
		{
			return secure_extract(source, &parts.headers, &parts.extensions)
				.map(Self)
				.ok_or_else(|| err!("Can't extract client IP from configured http.ip_source"));
		}

		insecure_fallback(&parts.headers, &parts.extensions)
			.map(Self)
			.ok_or_else(|| err!("Can't extract `ClientIp`, provide `axum::extract::ConnectInfo`"))
	}
}

impl fmt::Display for ClientIp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Display::fmt(&self.0, f) }
}

impl<S> FromRequestParts<S> for RateLimitIp
where
	S: Sync,
{
	type Rejection = (StatusCode, &'static str);

	async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
		rate_limit_ip(parts).map(Self)
	}
}

pub(crate) fn rate_limit_ip(parts: &Parts) -> Result<IpAddr, (StatusCode, &'static str)> {
	let source = parts
		.extensions
		.get()
		.map(|ConfiguredIpSource(source): &ConfiguredIpSource| *source)
		.unwrap_or(IpSource::ConnectInfo);

	secure_extract(source, &parts.headers, &parts.extensions)
		.ok_or((StatusCode::INTERNAL_SERVER_ERROR, "Can't extract authentication rate-limit IP"))
}

fn peer_is_trusted(extensions: &Extensions) -> bool {
	let Some(ConnectInfo(addr)) = extensions.get::<ConnectInfo<SocketAddr>>() else {
		return false;
	};

	let peer = addr.ip().to_canonical();

	peer.is_loopback()
		|| extensions
			.get::<TrustedPeerSubnets>()
			.is_some_and(|TrustedPeerSubnets(nets)| nets.iter().any(|net| net.contains(&peer)))
}

fn secure_extract(
	source: IpSource,
	headers: &HeaderMap,
	extensions: &Extensions,
) -> Option<IpAddr> {
	match source {
		| IpSource::ConnectInfo => extensions
			.get::<ConnectInfo<SocketAddr>>()
			.map(|ConnectInfo(addr)| addr.ip()),
		| IpSource::RightmostXForwardedFor => rightmost_x_forwarded_for(headers),
		| IpSource::RightmostForwarded => rightmost_forwarded(headers),
		| IpSource::XRealIp => single_ip_header(headers, "x-real-ip"),
		| IpSource::CfConnectingIp => single_ip_header(headers, "cf-connecting-ip"),
		| IpSource::TrueClientIp => single_ip_header(headers, "true-client-ip"),
		| IpSource::FlyClientIp => single_ip_header(headers, "fly-client-ip"),
		| IpSource::CloudFrontViewerAddress => cloudfront_viewer_address(headers),
	}
}

fn rightmost_x_forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
	headers
		.get_all("x-forwarded-for")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|s| s.split(','))
		.filter_map(|s| s.trim().parse::<IpAddr>().ok())
		.next_back()
}

fn rightmost_forwarded(headers: &HeaderMap) -> Option<IpAddr> {
	headers
		.get_all("forwarded")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|s| s.split(','))
		.filter_map(parse_forwarded_for)
		.next_back()
}

/// Leftmost header scan with `ConnectInfo` fallback.
fn insecure_fallback(headers: &HeaderMap, extensions: &Extensions) -> Option<IpAddr> {
	leftmost_x_forwarded_for(headers)
		.or_else(|| leftmost_forwarded(headers))
		.or_else(|| single_ip_header(headers, "x-real-ip"))
		.or_else(|| single_ip_header(headers, "fly-client-ip"))
		.or_else(|| single_ip_header(headers, "true-client-ip"))
		.or_else(|| single_ip_header(headers, "cf-connecting-ip"))
		.or_else(|| cloudfront_viewer_address(headers))
		.or_else(|| {
			extensions
				.get::<ConnectInfo<SocketAddr>>()
				.map(|ConnectInfo(addr)| addr.ip())
		})
}

fn leftmost_x_forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
	headers
		.get_all("x-forwarded-for")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|s| s.split(','))
		.find_map(|s| s.trim().parse::<IpAddr>().ok())
}

/// Parse `for=` from the leftmost RFC 7239 stanza. Tolerates quoted
/// values, bracketed IPv6, and an optional `:port` suffix.
fn leftmost_forwarded(headers: &HeaderMap) -> Option<IpAddr> {
	headers
		.get_all("forwarded")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|s| s.split(','))
		.find_map(parse_forwarded_for)
}

fn parse_forwarded_for(stanza: &str) -> Option<IpAddr> {
	let for_value = stanza
		.split(';')
		.find_map(|part| {
			let (k, v) = part.split_once('=')?;
			k.trim()
				.eq_ignore_ascii_case("for")
				.then_some(v.trim())
		})?
		.trim_matches('"');

	let bracketed = for_value
		.strip_prefix('[')
		.and_then(|s| s.split_once(']'))
		.map(|(ip, _rest)| ip);

	let candidate = bracketed
		.or_else(|| for_value.rsplit_once(':').map(|(ip, _port)| ip))
		.unwrap_or(for_value);

	candidate.trim().parse::<IpAddr>().ok()
}

fn single_ip_header(headers: &HeaderMap, name: &'static str) -> Option<IpAddr> {
	headers
		.get(name)
		.and_then(|v| v.to_str().ok())
		.and_then(|s| s.trim().parse::<IpAddr>().ok())
}

fn cloudfront_viewer_address(headers: &HeaderMap) -> Option<IpAddr> {
	headers
		.get("cloudfront-viewer-address")
		.and_then(|v| v.to_str().ok())
		.and_then(|s| s.rsplit_once(':').map(|(ip, _port)| ip))
		.and_then(|s| s.trim().parse::<IpAddr>().ok())
}

#[cfg(test)]
mod tests {
	use std::{
		iter,
		net::{IpAddr, SocketAddr},
		sync::Arc,
	};

	use axum::{
		body::to_bytes,
		extract::{ConnectInfo, FromRequestParts},
		http::{Request, StatusCode, header::CONTENT_TYPE, request::Parts},
		response::IntoResponse,
	};
	use ipnet::IpNet;
	use serde_json::{Value, from_slice, json};
	use tuwunel_core::{
		Result,
		config::{IpSource, UNIX_SOCKET_PEER},
	};

	use super::{ClientIp, ConfiguredIpSource, TrustedPeerSubnets, rate_limit_ip};

	const NO_ADDRESS: &str = "Can't extract client IP from configured http.ip_source";

	#[test]
	fn rate_limit_default_ignores_forwarded_headers() {
		let peer: SocketAddr = "203.0.113.9:443".parse().unwrap();
		let (parts, ()) = Request::builder()
			.extension(ConnectInfo(peer))
			.header("X-Forwarded-For", "192.0.2.1")
			.header("Forwarded", "for=192.0.2.2")
			.header("X-Real-IP", "192.0.2.3")
			.body(())
			.unwrap()
			.into_parts();

		assert_eq!(rate_limit_ip(&parts).unwrap(), peer.ip());
	}

	#[test]
	fn rate_limit_configured_source_has_no_trusted_peer_bypass() {
		let expected = IpAddr::from([203, 0, 113, 9]);

		for peer in ["127.0.0.1:443", "172.18.0.5:443"] {
			let peer: SocketAddr = peer.parse().unwrap();
			let (parts, ()) = Request::builder()
				.extension(ConnectInfo(peer))
				.extension(trusted(&["172.18.0.0/16"]))
				.extension(ConfiguredIpSource(IpSource::RightmostXForwardedFor))
				.header("X-Forwarded-For", "192.0.2.1, 203.0.113.9")
				.body(())
				.unwrap()
				.into_parts();

			assert_eq!(rate_limit_ip(&parts).unwrap(), expected);
		}
	}

	#[test]
	fn rate_limit_connect_info_ignores_headers_on_loopback() {
		let peer: SocketAddr = "127.0.0.1:443".parse().unwrap();
		let (parts, ()) = Request::builder()
			.extension(ConnectInfo(peer))
			.extension(ConfiguredIpSource(IpSource::ConnectInfo))
			.header("X-Forwarded-For", "192.0.2.1")
			.body(())
			.unwrap()
			.into_parts();

		assert_eq!(rate_limit_ip(&parts).unwrap(), peer.ip());
	}

	#[test]
	fn rate_limit_missing_address_refuses_fallback() {
		let headers_only = parts([("X-Forwarded-For", "192.0.2.1")]);
		let peer: SocketAddr = "127.0.0.1:443".parse().unwrap();
		let (missing_header, ()) = Request::builder()
			.extension(ConnectInfo(peer))
			.extension(ConfiguredIpSource(IpSource::RightmostXForwardedFor))
			.body(())
			.unwrap()
			.into_parts();

		assert_eq!(
			rate_limit_ip(&headers_only).unwrap_err().0,
			StatusCode::INTERNAL_SERVER_ERROR
		);

		assert_eq!(
			rate_limit_ip(&missing_header).unwrap_err().0,
			StatusCode::INTERNAL_SERVER_ERROR
		);
	}

	fn trusted(nets: &[&str]) -> TrustedPeerSubnets {
		let nets: Arc<[IpNet]> = nets
			.iter()
			.map(|s| s.parse().expect("test CIDR"))
			.collect();

		TrustedPeerSubnets(nets)
	}

	fn parts(headers: impl IntoIterator<Item = (&'static str, &'static str)>) -> Parts {
		let mut request = Request::builder().uri("/");
		for (name, value) in headers {
			request = request.header(name, value);
		}
		let (parts, ()) = request.body(()).unwrap().into_parts();
		parts
	}

	#[tokio::test]
	async fn x_forwarded_for_uses_leftmost_ip() {
		let mut parts = parts([("X-Forwarded-For", "1.1.1.1, 2.2.2.2")]);
		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "1.1.1.1");
	}

	async fn extract_client_ip(parts: &mut Parts) -> Result<ClientIp> {
		ClientIp::from_request_parts(parts, &()).await
	}

	#[tokio::test]
	async fn x_forwarded_for_takes_priority_over_x_real_ip() {
		let mut parts =
			parts([("X-Forwarded-For", "1.1.1.1, 2.2.2.2"), ("X-Real-Ip", "3.3.3.3")]);
		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "1.1.1.1");
	}

	#[tokio::test]
	async fn x_forwarded_for_accepts_ipv6() {
		let mut parts = parts([("X-Forwarded-For", "2001:db8::1, 2001:db8::2")]);
		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "2001:db8::1");
	}

	#[tokio::test]
	async fn x_real_ip_works() {
		let mut parts = parts([("X-Real-Ip", "1.2.3.4")]);
		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "1.2.3.4");
	}

	#[tokio::test]
	async fn malformed_headers_fall_through_to_next_valid_source() {
		let mut parts = parts([
			("X-Forwarded-For", "foo"),
			("X-Real-Ip", "foo"),
			("Forwarded", "foo"),
			("Forwarded", "for=1.1.1.1;proto=https;by=2.2.2.2"),
		]);
		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "1.1.1.1");
	}

	#[tokio::test]
	async fn no_headers_or_connect_info_rejects() {
		let mut parts = parts(iter::empty());
		let err = extract_client_ip(&mut parts).await.unwrap_err();

		assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
		assert!(err.to_string().contains("ConnectInfo"), "{err:?}");
	}

	#[tokio::test]
	async fn configured_source_uses_secure_extraction() {
		let mut parts = parts([("X-Forwarded-For", "1.1.1.1, 2.2.2.2")]);
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));
		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "2.2.2.2");
	}

	#[tokio::test]
	async fn configured_source_without_matching_header_rejects() {
		let mut parts = parts(iter::empty());
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		assert_refused(&mut parts).await;
	}

	async fn assert_refused(parts: &mut Parts) {
		let err = extract_client_ip(parts).await.unwrap_err();

		assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
		assert_eq!(err.to_string(), NO_ADDRESS);
	}

	#[tokio::test]
	async fn a_missing_address_is_answered_with_a_matrix_error() {
		let response = extract_client_ip(&mut configured(parts([])))
			.await
			.unwrap_err()
			.into_response();

		assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
		assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), "application/json");

		let body = to_bytes(response.into_body(), usize::MAX)
			.await
			.unwrap();

		let body: Value = from_slice(&body).unwrap();

		assert_eq!(body, json!({ "errcode": "M_UNKNOWN", "error": NO_ADDRESS }));
	}

	fn configured(mut parts: Parts) -> Parts {
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		parts
	}

	#[tokio::test]
	async fn connect_info_fallback_uses_real_socket_addr_without_config() {
		let socket_addr = SocketAddr::from(([203, 0, 113, 9], 4567));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip, socket_addr.ip());
	}

	#[tokio::test]
	async fn loopback_peer_bypasses_configured_source_for_locally_connected_bridges() {
		let socket_addr = SocketAddr::from(([127, 0, 0, 1], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip, socket_addr.ip());
	}

	#[tokio::test]
	async fn unix_socket_peer_bypasses_configured_source() {
		let (mut parts, ()) = Request::builder()
			.extension(ConnectInfo(UNIX_SOCKET_PEER))
			.extension(ConfiguredIpSource(IpSource::RightmostXForwardedFor))
			.body(())
			.unwrap()
			.into_parts();

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();

		assert_eq!(ip, UNIX_SOCKET_PEER.ip());
	}

	#[tokio::test]
	async fn loopback_peer_with_proxy_header_still_uses_insecure_fallback() {
		// When a loopback peer also forwards a proxy header (e.g. a local
		// reverse proxy in a sidecar), the insecure leftmost-XFF behaviour wins
		// over the loopback ConnectInfo fallback, matching how the unconfigured
		// path already behaves.
		let socket_addr = SocketAddr::from(([127, 0, 0, 1], 38000));
		let mut parts = parts([("X-Forwarded-For", "9.9.9.9")]);
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "9.9.9.9");
	}

	#[tokio::test]
	async fn ipv6_loopback_peer_also_bypasses_configured_source() {
		let socket_addr = SocketAddr::from(([0_u16, 0, 0, 0, 0, 0, 0, 1], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip, socket_addr.ip());
	}

	#[tokio::test]
	async fn non_loopback_peer_with_configured_source_still_rejects() {
		let socket_addr = SocketAddr::from(([203, 0, 113, 9], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		assert_refused(&mut parts).await;
	}

	#[tokio::test]
	async fn trusted_subnet_peer_bypasses_configured_source() {
		let socket_addr = SocketAddr::from(([172, 18, 0, 5], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));
		parts
			.extensions
			.insert(trusted(&["172.18.0.0/16"]));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip, socket_addr.ip());
	}

	#[tokio::test]
	async fn trusted_subnet_peer_with_proxy_header_uses_insecure_fallback() {
		let socket_addr = SocketAddr::from(([172, 18, 0, 5], 38000));
		let mut parts = parts([("X-Forwarded-For", "9.9.9.9")]);
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));
		parts
			.extensions
			.insert(trusted(&["172.18.0.0/16"]));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip.to_string(), "9.9.9.9");
	}

	#[tokio::test]
	async fn non_trusted_peer_with_subnets_configured_still_rejects() {
		let socket_addr = SocketAddr::from(([203, 0, 113, 9], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));
		parts
			.extensions
			.insert(trusted(&["172.18.0.0/16"]));

		assert_refused(&mut parts).await;
	}

	#[tokio::test]
	async fn ipv6_trusted_subnet_peer_bypasses_configured_source() {
		let socket_addr = SocketAddr::from(([0xFD00_u16, 0, 0, 0, 0, 0, 0, 1], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));
		parts.extensions.insert(trusted(&["fd00::/8"]));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip, socket_addr.ip());
	}

	#[tokio::test]
	async fn trusted_single_host_cidr_matches_only_that_address() {
		let configured = ConfiguredIpSource(IpSource::RightmostXForwardedFor);

		let mut listed = parts(iter::empty());
		listed
			.extensions
			.insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 5], 38000))));
		listed.extensions.insert(configured);
		listed
			.extensions
			.insert(trusted(&["10.0.0.5/32"]));

		let ClientIp(ip) = extract_client_ip(&mut listed).await.unwrap();
		assert_eq!(ip.to_string(), "10.0.0.5");

		let mut neighbour = parts(iter::empty());
		neighbour
			.extensions
			.insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 6], 38000))));
		neighbour.extensions.insert(configured);
		neighbour
			.extensions
			.insert(trusted(&["10.0.0.5/32"]));

		let err = extract_client_ip(&mut neighbour)
			.await
			.unwrap_err();

		assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
	}

	#[tokio::test]
	async fn loopback_still_bypasses_when_trusted_subnets_extension_absent() {
		let socket_addr = SocketAddr::from(([127, 0, 0, 1], 38000));
		let mut parts = parts(iter::empty());
		parts.extensions.insert(ConnectInfo(socket_addr));
		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::RightmostXForwardedFor));

		let ClientIp(ip) = extract_client_ip(&mut parts).await.unwrap();
		assert_eq!(ip, socket_addr.ip());
	}
}
