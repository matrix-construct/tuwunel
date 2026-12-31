use std::{
	mem::swap,
	net::{IpAddr, SocketAddr},
	ops::Deref,
	sync::{Arc, LazyLock},
	time::Duration,
};

use bytes::{Bytes, BytesMut};
use http::{Response as HttpResponse, response::Builder};
use ipaddress::{IPAddress, ipv4::from_u32 as ipv4_from_u32};
use reqwest::{
	Client, ClientBuilder, RequestBuilder, Response, StatusCode, Url, dns::Resolve,
	header::HeaderValue, redirect::Policy,
};
use tuwunel_core::{
	Config, Err, Result,
	config::proxy::ProxySnapshot,
	debug,
	either::Either,
	err,
	error::error_chain,
	implement, trace,
	utils::{BoolExt, math::u64_from_usize_saturating, url::same_http_origin},
};
use url::Host;

use crate::{Services, resolver::Validating, service};

#[cfg(test)]
mod tests;

type DisableEncoding = fn(ClientBuilder) -> ClientBuilder;

/// The outbound HTTP clients, one per purpose.
///
/// Built once on first use for the service's proxy snapshot; each carries its
/// own resolver, timeouts and connection pool.
pub struct Clients {
	/// General HTTP requests using ordinary DNS resolution.
	pub default: Client,

	/// URL previews with interface selection and address validation.
	pub url_preview: Client,

	/// External media downloads with address and redirect validation.
	pub extern_media: Client,

	/// Server discovery through well-known documents with bounded timeouts.
	pub well_known: Client,

	/// Federation requests with the configured federation timeout and idle pool.
	pub federation: Federation,

	/// Federation requests with the extended Synapse read timeout.
	pub synapse: Federation,

	/// Outbound federation transactions with the sender timeout and one idle
	/// connection per host.
	pub sender: Federation,

	/// Application service requests using their configured resolver and timeouts.
	pub appservice: Client,

	/// Push gateway requests with address and redirect validation.
	pub pusher: Client,

	/// Web Push requests with the push gateway's address validation, no
	/// redirects, and HTTPS only.
	pub webpush: Client,

	/// OAuth provider requests with redirects disabled.
	pub oauth: Client,

	/// Media on an OAuth provider's own origin, following redirects only
	/// within the origin the request started at.
	///
	/// A redirect leaving it comes back as the response, so the caller can
	/// request that hop through a screened client.
	pub oauth_media: Client,

	/// Antispam receiver requests.
	///
	/// These requests carry the receiver's secret, so the client follows no
	/// redirects and keeps wire logging off even in debug builds.
	pub antispam: Client,

	/// Client for LiveKit RoomService requests.
	///
	/// These requests carry an API token, so the client follows no redirects
	/// and keeps wire logging off even in debug builds.
	#[cfg(feature = "livekit")]
	pub livekit: Client,

	/// Federation requests fetching LiveKit tokens from other servers.
	///
	/// This pair uses the federation transport settings with wire logging
	/// off, even in debug builds, because a successful answer is a usable call
	/// token.
	#[cfg(feature = "livekit")]
	pub livekit_federation: Federation,
}

/// Separate DNS resolvers and connection pools for direct and SRV routes.
///
/// Route selection keeps requests with identical URL authorities from reusing
/// a connection opened for the other DNS route.
pub struct Federation {
	direct: Client,
	srv: Client,
}

pub struct Service {
	pub clients: LazyLock<Clients, Box<dyn FnOnce() -> Clients + Send>>,

	/// Effective proxy policy for this generation of clients.
	///
	/// The snapshot keeps client routing, DNS exemptions, and response checks
	/// aligned even if configuration or environment values later change.
	pub proxy: Arc<ProxySnapshot>,
	pub cidr_range_denylist: Arc<[IPAddress]>,
}

impl Deref for Service {
	type Target = Clients;

	fn deref(&self) -> &Self::Target { &self.clients }
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		let config = &args.server.config;
		let proxy = Arc::new(ProxySnapshot::new(&config.proxy)?);

		probe_tls(config, &proxy)?;

		let cidr_range_denylist = config
			.network
			.http
			.ip_range_denylist
			.iter()
			.map(IPAddress::parse)
			.inspect(|cidr| trace!("Denied CIDR range: {cidr:?}"))
			.collect::<Result<Vec<_>, String>>()
			.map(Arc::from)
			.map_err(|e| err!(Config("network.http.ip_range_denylist", e)))?;

		Ok(Arc::new(Self {
			clients: LazyLock::new(Box::new({
				let services = args.services.clone();

				move || make_clients(&services).expect("failed to construct clients")
			})),

			proxy,
			cidr_range_denylist,
		}))
	}

	fn name(&self) -> &str { service::make_name(std::module_path!()) }
}

impl Federation {
	#[inline]
	pub(crate) fn for_srv(&self, srv: bool) -> &Client {
		if srv { &self.srv } else { &self.direct }
	}
}

/// Fails startup when an HTTPS client cannot be constructed.
///
/// The clients are built lazily on first use, so a platform trust store that
/// yields no roots surfaces as a panic inside whichever worker reaches for a
/// client first. Probing once at startup turns that into a legible boot error.
fn probe_tls(config: &Config, proxy: &ProxySnapshot) -> Result {
	base(config, proxy, None)?
		.build()
		.map(drop)
		.map_err(|e| {
			err!(error!(
				chain = %error_chain(&e),
				"Failed to construct an HTTPS client. If the system trust store is empty, \
				 install a CA bundle (ca-certificates on Debian and Ubuntu) or point \
				 SSL_CERT_FILE at one.",
			))
		})
}

fn make_clients(services: &Services) -> Result<Clients> {
	macro_rules! with {
		($builder:ident => $make:expr) => {{
			let $builder = base(&services.config, &services.client.proxy, None)?;

			$make.build()?
		}};
		($name:literal, $builder:ident => $make:expr) => {{
			let $builder = base(&services.config, &services.client.proxy, Some($name))?;

			$make.build()?
		}};
	}

	let federation_transport = |cb: ClientBuilder| {
		let transport = &services.config.federation.transport;

		cb.read_timeout(Duration::from_secs(transport.timeout))
			.pool_max_idle_per_host(transport.idle_per_host.into())
			.pool_idle_timeout(Duration::from_secs(transport.idle_timeout))
			.redirect(Policy::none())
	};

	let federation = make_federation(services, federation_transport)?;

	#[cfg(feature = "livekit")]
	let livekit_federation =
		make_federation(services, |cb| federation_transport(cb).connection_verbose(false))?;

	let synapse = make_federation(services, |cb| {
		cb.read_timeout(Duration::from_secs(305))
			.pool_max_idle_per_host(0)
			.redirect(Policy::none())
	})?;

	let sender = make_federation(services, |cb| {
		cb.read_timeout(Duration::from_secs(services.config.sending.timeout))
			.timeout(Duration::from_secs(services.config.sending.timeout))
			.pool_max_idle_per_host(1)
			.pool_idle_timeout(Duration::from_secs(services.config.sending.idle_timeout))
			.redirect(Policy::none())
	})?;

	let default = with!(cb => cb.dns_resolver(Arc::clone(&services.resolver.resolver)));

	let url_preview = with!("preview", cb => preview_builder(services, cb)?);

	let extern_media = with!(cb => cb
			.dns_resolver(Validating::new(
				Arc::clone(&services.resolver.resolver),
				Arc::clone(&services.client.cidr_range_denylist),
				services.client.proxy.shared_hosts(),
			))
			.redirect(guarded_redirect(services, 3)));

	let well_known = with!(cb => cb
			.dns_resolver(Arc::clone(&services.resolver.resolver))
			.connect_timeout(Duration::from_secs(
				services.config.network.discovery.conn_timeout,
			))
			.read_timeout(Duration::from_secs(services.config.network.discovery.timeout))
			.timeout(Duration::from_secs(services.config.network.discovery.timeout))
			.pool_max_idle_per_host(0)
			// Discovery always starts over HTTPS; this refuses redirects to plain HTTP.
			.https_only(true)
			.redirect(guarded_redirect(services, 30))); // as many as MSC2499 has a client follow

	let antispam = with!(cb => cb
		.dns_resolver(Arc::clone(&services.resolver.resolver))
		.redirect(Policy::none())
		.connection_verbose(false));

	#[cfg(feature = "livekit")]
	let livekit = with!(cb => cb
		.dns_resolver(Arc::clone(&services.resolver.resolver))
		.redirect(Policy::none())
		.connection_verbose(false));

	Ok(Clients {
		default,
		url_preview,
		extern_media,

		well_known,

		federation,
		synapse,
		sender,

		appservice: with!(cb => appservice_builder(services, cb)),

		pusher: with!(cb => pusher_builder(services, cb).redirect(guarded_redirect(services, 2))),

		webpush: with!(cb => pusher_builder(services, cb)
			.redirect(Policy::none())
			.https_only(true)),

		oauth: with!(cb => cb
			.dns_resolver(Arc::clone(&services.resolver.resolver))
			.redirect(Policy::limited(0))
			.pool_max_idle_per_host(1)),

		oauth_media: with!(cb => cb
			.dns_resolver(Arc::clone(&services.resolver.resolver))
			.redirect(same_origin_redirect(3))
			.pool_max_idle_per_host(1)),

		antispam,

		#[cfg(feature = "livekit")]
		livekit,
		#[cfg(feature = "livekit")]
		livekit_federation,
	})
}

#[cfg(unix)]
pub(crate) fn make_appservice_unix(services: &Services, path: &str) -> Result<Client> {
	let builder = base(&services.config, &services.client.proxy, None)?;
	let client = appservice_builder(services, builder)
		.no_proxy()
		.unix_socket(path)
		.build()?;

	Ok(client)
}

fn appservice_builder(services: &Services, builder: ClientBuilder) -> ClientBuilder {
	builder
		.dns_resolver(appservice_resolver(services))
		.connect_timeout(Duration::from_secs(5))
		.read_timeout(Duration::from_secs(services.config.appservice_client.timeout))
		.timeout(Duration::from_secs(services.config.appservice_client.timeout))
		.pool_max_idle_per_host(1)
		.pool_idle_timeout(Duration::from_secs(services.config.appservice_client.idle_timeout))
		.redirect(Policy::limited(2))
}

fn make_federation(
	services: &Services,
	configure: impl Fn(ClientBuilder) -> ClientBuilder,
) -> Result<Federation> {
	let builder = || base(&services.config, &services.client.proxy, None);
	let direct = builder()?.dns_resolver(Arc::clone(&services.resolver.resolver));
	let srv = builder()?.dns_resolver(Arc::clone(&services.resolver.resolver.hooked));

	Ok(Federation {
		direct: configure(direct).build()?,
		srv: configure(srv).build()?,
	})
}

/// Construction for the URL preview client: bound to the configured
/// interface and resolving through the CIDR-validating resolver.
///
/// The configured User-Agent is applied per request rather than here, so a
/// configuration reload takes effect without rebuilding the client.
fn preview_builder(services: &Services, builder: ClientBuilder) -> Result<ClientBuilder> {
	let interface = &services.config.media.url_preview.bound_interface;

	let bind_addr = interface.clone().and_then(Either::left);
	let bind_iface = interface.clone().and_then(Either::right);

	let resolver = Validating::new(
		Arc::clone(&services.resolver.resolver),
		Arc::clone(&services.client.cidr_range_denylist),
		services.client.proxy.shared_hosts(),
	);

	Ok(builder_interface(builder, bind_iface.as_deref())?
		.local_address(bind_addr)
		.dns_resolver(resolver)
		.redirect(guarded_redirect(services, 3)))
}

/// Construction shared by the push gateway and Web Push clients.
///
/// Both request URLs a user supplied, so both resolve through the
/// CIDR-validating resolver; each client sets its own redirect policy.
fn pusher_builder(services: &Services, builder: ClientBuilder) -> ClientBuilder {
	let resolver = Validating::new(
		Arc::clone(&services.resolver.resolver),
		Arc::clone(&services.client.cidr_range_denylist),
		services.client.proxy.shared_hosts(),
	);

	builder
		.dns_resolver(resolver)
		.pool_max_idle_per_host(1)
		.pool_idle_timeout(Duration::from_secs(services.config.push.idle_timeout))
}

fn guarded_redirect(services: &Services, max: usize) -> Policy {
	let proxy = Arc::clone(&services.client.proxy);
	let denylist = Arc::clone(&services.client.cidr_range_denylist);
	let limited = Policy::limited(max);

	Policy::custom(move |attempt| {
		if proxy.resolver_alias(attempt.url()) || !valid_cidr_range_url(&denylist, attempt.url())
		{
			attempt.error("redirect destination is not allowed")
		} else {
			limited.redirect(attempt)
		}
	})
}

/// Follows up to `max` redirects within the origin the request started at.
///
/// The first redirect leaving that origin is not followed: it comes back as
/// the response, for the caller to request through a screened client if at
/// all. Past `max`, the request fails.
fn same_origin_redirect(max: usize) -> Policy {
	let limited = Policy::limited(max);

	Policy::custom(move |attempt| {
		let start = attempt.previous().first();

		if start.is_some_and(|start| same_http_origin(start, attempt.url())) {
			limited.redirect(attempt)
		} else {
			attempt.stop()
		}
	})
}

/// Whether a status is a redirect the clients follow.
///
/// A caller handling a redirect the client stopped at treats any other status,
/// a 304 included, as the response itself.
#[must_use]
pub fn is_followed_redirect(status: StatusCode) -> bool {
	matches!(
		status,
		StatusCode::MOVED_PERMANENTLY
			| StatusCode::FOUND
			| StatusCode::SEE_OTHER
			| StatusCode::TEMPORARY_REDIRECT
			| StatusCode::PERMANENT_REDIRECT
	)
}

fn valid_cidr_range_url(denylist: &[IPAddress], url: &Url) -> bool {
	let ip = match url.host() {
		| Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
		| Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
		| Some(Host::Domain(_)) | None => return true,
	};

	valid_cidr_range_ip(denylist, ip)
}

/// Checks an address against a CIDR denylist.
///
/// An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) connects to its embedded
/// IPv4 address, so it must pass the IPv4 ranges as well as the IPv6 ones.
pub(crate) fn valid_cidr_range_ip(denylist: &[IPAddress], ip: IpAddr) -> bool {
	let allowed = |ip: IpAddr| {
		let ip = ipaddress_from_std(ip);

		denylist.iter().all(|cidr| !cidr.includes(&ip))
	};

	let canonical = ip.to_canonical();

	allowed(ip) && (canonical == ip || allowed(canonical))
}

fn base(config: &Config, proxy: &ProxySnapshot, name: Option<&str>) -> Result<ClientBuilder> {
	let user_agent = tuwunel_core::version::user_agent();
	let user_agent: HeaderValue = name
		.map(|name| format!("{user_agent} {name}").try_into())
		.unwrap_or_else(|| user_agent.try_into())?;

	let builder = Client::builder()
		.connect_timeout(Duration::from_secs(config.network.http.conn_timeout))
		.read_timeout(Duration::from_secs(config.network.http.timeout))
		.timeout(Duration::from_secs(config.network.http.total_timeout))
		.pool_idle_timeout(Duration::from_secs(config.network.http.idle_timeout))
		.pool_max_idle_per_host(config.network.http.idle_per_host.into())
		.user_agent(user_agent)
		.redirect(Policy::limited(6))
		.danger_accept_invalid_certs(config.network.http.allow_invalid_tls_certificates)
		.connection_verbose(cfg!(debug_assertions))
		// Check if env var is set to avoid locking the keyfile mutex on every connection open
		.tls_sslkeylogfile(std::env::var_os("SSLKEYLOGFILE").is_some());

	let encodings: [(bool, DisableEncoding); 3] = [
		(config.network.http.gzip, ClientBuilder::no_gzip),
		(config.network.http.brotli, ClientBuilder::no_brotli),
		(config.network.http.zstd, ClientBuilder::no_zstd),
	];

	let builder = encodings
		.into_iter()
		.filter(|(enabled, _)| !enabled)
		.fold(builder, |builder, (_, disable)| disable(builder));

	Ok(proxy.configure(builder))
}

/// Reads a response whole, as the type ruma parses, with a body of at most
/// `limit` bytes.
///
/// An unsuccessful status is no error here: the caller judges it.
#[tracing::instrument(level = "trace", skip(response))]
pub async fn read_http_response(response: Response, limit: usize) -> Result<HttpResponse<Bytes>> {
	let (head, response) = split_head(response);
	let body = read_response_capped(response, limit).await?;
	let response = head
		.body(body)
		.expect("reqwest body is valid http body");

	Ok(response)
}

fn split_head(mut response: Response) -> (Builder, Response) {
	let mut head = HttpResponse::builder()
		.status(response.status())
		.version(response.version());

	let headers = head
		.headers_mut()
		.expect("http::response::Builder is usable");

	swap(response.headers_mut(), headers);

	(head, response)
}

/// Prevents a remote peer from forcing unbounded response-body allocation.
///
/// An advertised `Content-Length` above `limit` is rejected before the body
/// buffer is allocated. The streaming loop enforces the same bound when the
/// length is absent or inaccurate.
pub async fn read_response_capped(mut response: Response, limit: usize) -> Result<Bytes> {
	let mut body = match response.content_length() {
		| Some(len) if len > u64_from_usize_saturating(limit) => {
			debug!(%len, %limit, "rejecting response: advertised body exceeds limit");
			return Err!(ResponseTooLarge(
				"Response body length {len} exceeds the {limit} byte limit"
			));
		},
		| Some(len) => BytesMut::with_capacity(usize::try_from(len).unwrap_or(limit)),
		| None => BytesMut::new(),
	};
	while let Some(chunk) = response.chunk().await? {
		if body.len().saturating_add(chunk.len()) > limit {
			debug!(%limit, "rejecting response: streamed body exceeds limit");
			return Err!(ResponseTooLarge("Response body exceeds the {limit} byte limit"));
		}

		body.extend_from_slice(&chunk);
	}

	Ok(body.freeze())
}

#[cfg(any(
	target_os = "android",
	target_os = "fuchsia",
	target_os = "linux"
))]
fn builder_interface(builder: ClientBuilder, config: Option<&str>) -> Result<ClientBuilder> {
	if let Some(iface) = config {
		Ok(builder.interface(iface))
	} else {
		Ok(builder)
	}
}

#[cfg(not(any(
	target_os = "android",
	target_os = "fuchsia",
	target_os = "linux"
)))]
fn builder_interface(builder: ClientBuilder, config: Option<&str>) -> Result<ClientBuilder> {
	use tuwunel_core::Err;

	config.map_or_else(
		|| Ok(builder),
		|iface| {
			Err!(
				"Binding to network-interface {iface:?} by name is not supported on this \
				 platform."
			)
		},
	)
}

fn appservice_resolver(services: &Services) -> Arc<dyn Resolve> {
	if services
		.server
		.config
		.network
		.dns
		.passthru_appservices
	{
		services.resolver.resolver.passthru.clone()
	} else {
		services.resolver.resolver.clone()
	}
}

/// Sends a request through a guarded client, screening both ends.
///
/// The URL is checked before anything is sent and the answering address once
/// the response arrives, so no caller can skip either half.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn send_screened(&self, request: RequestBuilder) -> Result<Response> {
	let (client, request) = request.build_split();
	let request = request?;

	self.check_url_host(request.url())?;

	let response = client.execute(request).await?;

	self.check_remote_addr(&response)?;

	Ok(response)
}

/// Refuses a URL the guarded clients must not request.
///
/// A host the proxy resolves locally is refused, as is an IP literal the
/// denylist covers. A domain name passes here and is screened by the client's
/// validating resolver when it connects.
#[implement(Service)]
pub fn check_url_host(&self, url: &Url) -> Result {
	if self.proxy.resolver_alias(url) {
		return Err!(Request(Forbidden(
			"Requesting a locally resolved proxy endpoint is forbidden"
		)));
	}

	let host = url
		.host()
		.ok_or_else(|| err!(Request(Unknown("URL has no host"))))?;

	let ip = match host {
		| Host::Domain(_) => return Ok(()),
		| Host::Ipv4(v4) => IpAddr::V4(v4),
		| Host::Ipv6(v6) => IpAddr::V6(v6),
	};

	allowed_address(self.valid_cidr_range_ip(ip))
}

fn allowed_address(allowed: bool) -> Result {
	BoolExt::ok_or_else(allowed, || {
		err!(Request(Forbidden("Requesting from this address is forbidden")))
	})
}

/// Screens a guarded client's response by the address that answered it.
///
/// A missing peer address cannot be screened, so it fails closed; a proxied
/// response is screened at the proxy route instead.
#[implement(Service)]
pub fn check_remote_addr(&self, response: &Response) -> Result {
	let Some(remote_addr) = response.remote_addr() else {
		return Err!(Request(Forbidden("Response has no peer address")));
	};

	let url = response.url();

	// The host only: push endpoint paths and queries carry subscription tokens.
	debug!(host = url.host_str(), ?remote_addr, "Response remote address");

	allowed_address(self.valid_cidr_range_remote_addr(url, remote_addr))
}

/// Checks a response peer against the CIDR policy used by guarded clients.
///
/// A proxied response is screened at the proxy route instead; direct responses
/// remain subject to the destination denylist.
#[implement(Service)]
#[inline]
#[must_use]
pub fn valid_cidr_range_remote_addr(&self, url: &Url, remote_addr: SocketAddr) -> bool {
	self.valid_cidr_range_ip(remote_addr.ip()) || self.proxied(url)
}

#[inline]
#[must_use]
#[implement(Service)]
pub fn valid_cidr_range(&self, ip: &IPAddress) -> bool {
	self.cidr_range_denylist
		.iter()
		.all(|cidr| !cidr.includes(ip))
}

#[implement(Service)]
#[inline]
#[must_use]
pub fn valid_cidr_range_ip(&self, ip: IpAddr) -> bool {
	valid_cidr_range_ip(&self.cidr_range_denylist, ip)
}

/// Checks an HTTP URL against the CIDR denylist when its host is an IP literal.
///
/// Domain names pass here and remain subject to each consumer's resolution
/// policy.
#[implement(Service)]
#[inline]
#[must_use]
pub fn valid_cidr_range_url(&self, url: &Url) -> bool {
	valid_cidr_range_url(&self.cidr_range_denylist, url)
}

/// Reports whether this client generation proxies a request URL.
///
/// The result uses the same snapshotted configured or environment route that
/// was applied when the clients were built.
#[implement(Service)]
#[inline]
#[must_use]
pub fn proxied(&self, url: &Url) -> bool { self.proxy.intercepts(url) }

#[must_use]
pub(crate) fn ipaddress_from_std(ip: IpAddr) -> IPAddress {
	match ip {
		| IpAddr::V4(v4) =>
			ipv4_from_u32(u32::from(v4), 32).expect("/32 is always a valid prefix"),
		// ipv6::from_int would skip the regex parser but pulls in num-bigint.
		| IpAddr::V6(v6) =>
			IPAddress::parse(v6.to_string()).expect("Ipv6Addr Display output parses"),
	}
}
