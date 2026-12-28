#![cfg(test)]

use std::{
	io,
	net::{SocketAddr, TcpListener},
	sync::{Arc, Mutex},
	time::{Duration, SystemTime},
};

use axum::{
	Json, Router,
	extract::{Request, State},
	http::{
		HeaderValue, Method, StatusCode, Uri, Version,
		header::{CACHE_CONTROL, HOST, LOCATION},
	},
	response::{IntoResponse, Response},
};
use axum_server::tls_rustls::RustlsConfig;
use futures::future::pending;
use serde_json::json;
use tokio::{
	io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy_bidirectional},
	net::{TcpListener as TokioTcpListener, TcpStream},
	task::JoinSet,
	time::{sleep, timeout},
};
use tuwunel_core::{
	Result, implement,
	ruma::{
		ServerName,
		api::federation::discovery::get_server_version::v1::Request as VersionRequest,
		server_name,
	},
	utils::time::timepoint_ago,
};
use tuwunel_service::{
	Services,
	resolver::{cache::CachedDest, fed::FedDest},
};

use self::{
	fixture::boot,
	stub::{Stub, serve, serve_with, tls},
};

#[expect(dead_code)] // Only the readiness probe is used from the client harness.
mod client;
mod fixture;

#[expect(dead_code)] // The remote server here has a name of its own.
#[path = "fixture/stub.rs"]
mod stub;

const WELL_KNOWN: &str = "/.well-known/matrix/server";

// MSC2499 allows a well-known file this many bytes and redirects.
const MAX_SIZE: usize = 51_200;
const MAX_REDIRECTS: usize = 30;

const LATE: Duration = Duration::from_secs(2);

const MINUTE: Duration = Duration::from_mins(1);
const HOUR: Duration = Duration::from_hours(1);

/// The site and homeserver of the remote server, as one stub.
///
/// One address answers for both, so a request reaches the stub whichever route
/// it takes, and only the recorded host and tunnel tell the routes apart.
struct Peer<'a> {
	services: &'a Services,
	address: SocketAddr,
	remote: Remote,
}

#[derive(Clone, Default)]
struct Remote(Arc<Mutex<Record>>);

#[derive(Default)]
struct Record {
	/// How the well-known file is answered.
	site: Site,

	/// Host and protocol of each request for the version.
	sent: Vec<(String, Version)>,

	/// Requests for the well-known file, redirects included.
	asked: usize,

	/// Targets of the tunnels the relay opened.
	tunnels: Vec<String>,
}

#[derive(Clone, Default)]
enum Site {
	#[default]
	Down,
	Late,
	Gone,
	Hangs,
	File {
		body: String,
		redirects: usize,
	},
}

/// A request names the remote server as its name is written, and a route lives
/// as long as the server's well-known file says.
///
/// The remote server has a name that does not resolve, so the server under test
/// reaches it through a relay set as the proxy of such names, which leads every
/// tunnel to the stub.
#[test]
fn a_server_is_found_and_named_as_it_asks() -> Result {
	let relay = listen()?;
	let proxy = format!(
		r#"proxy.by_domain=[{{url="http://{}",include=["*.invalid"]}}]"#,
		relay.local_addr()?
	);

	let options = stub::OPTIONS
		.into_iter()
		.chain([proxy.as_str(), "network.discovery.timeout=30"]);

	boot("server-discovery", options, async |services, _| exercise(services, relay).await)
}

fn listen() -> io::Result<TcpListener> { TcpListener::bind(("127.0.0.1", 0)) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, relay: TcpListener) -> Result {
	let listener = listen()?;
	let address = listener.local_addr()?;
	let remote = Remote::default();
	let app = Router::new()
		.fallback(answer)
		.with_state(remote.clone());

	let _stub = serve(services, listener, app.clone()).await?;
	let _relay = tunnels(services, relay, address, remote.clone())?;
	let peer = Peer { services, address, remote };

	http2_names_the_server_without_the_port(&peer).await?;
	http1_names_the_server_without_the_port(&peer, app).await?;
	the_default_port_is_dialled_and_not_named(&peer).await?;
	a_named_port_stays_in_the_name(&peer).await?;
	a_route_lives_as_long_as_its_file_says(&peer).await?;
	a_delegation_outlives_an_outage(&peer).await?;
	a_removed_file_undoes_the_delegation(&peer).await?;
	a_route_ruled_out_is_not_left_behind(&peer).await?;
	a_missing_file_is_asked_for_again_soon(&peer).await?;
	a_route_too_old_is_not_kept(&peer).await?;
	a_kept_route_serves_while_the_site_hangs(&peer).await?;
	a_file_is_read_up_to_its_limits(&peer).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn http2_names_the_server_without_the_port(peer: &Peer<'_>) -> Result {
	let name = server_name!("http2.invalid");

	peer.store(name, &peer.stub(name.as_str(), HOUR, Duration::ZERO)?);

	assert_eq!(peer.version(name).await?, ("http2.invalid".into(), Version::HTTP_2));

	peer.services
		.federation
		.execute_raw(name, Method::GET, "/_matrix/federation/v1/version", None)
		.await?;

	assert_eq!(peer.sent(), ("http2.invalid".into(), Version::HTTP_2));

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn http1_names_the_server_without_the_port(peer: &Peer<'_>, app: Router) -> Result {
	let name = server_name!("http1.invalid");
	let listener = listen()?;
	let address = listener.local_addr()?;
	let _stub = serve_with(peer.services, listener, app, http1(&tls().await?))?;
	let route = peer.stub(name.as_str(), HOUR, Duration::ZERO)?;

	peer.store(name, &CachedDest { dest: FedDest::Literal(address), ..route });

	assert_eq!(peer.version(name).await?, ("http1.invalid".into(), Version::HTTP_11));

	Ok(())
}

fn http1(config: &RustlsConfig) -> RustlsConfig {
	let mut config = config.get_inner().as_ref().clone(); // alpn_protocols has no builder

	config.alpn_protocols = vec![b"http/1.1".to_vec()];
	RustlsConfig::from_config(Arc::new(config))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn the_default_port_is_dialled_and_not_named(peer: &Peer<'_>) -> Result {
	let name = server_name!("bare.invalid");

	peer.set(Site::Gone);

	assert_eq!(peer.version(name).await?.0, "bare.invalid");
	assert_eq!(peer.tunnel(), "bare.invalid:8448");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_named_port_stays_in_the_name(peer: &Peer<'_>) -> Result {
	let name = server_name!("ported.invalid:443");

	assert_eq!(peer.version(name).await?.0, "ported.invalid:443");
	assert_eq!(peer.tunnel(), "ported.invalid:443");

	let name = server_name!("delegated.invalid");

	peer.set(file("matrix.invalid:443"));

	assert_eq!(peer.version(name).await?.0, "matrix.invalid:443");
	assert_eq!(peer.tunnel(), "matrix.invalid:443");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_route_lives_as_long_as_its_file_says(peer: &Peer<'_>) -> Result {
	let name = server_name!("short.invalid");
	let stub = peer.address.to_string();

	peer.set(file(&stub));

	assert_eq!(peer.version(name).await?.0, stub);
	peer.assert_route(name, &stub, Duration::from_mins(10))
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_delegation_outlives_an_outage(peer: &Peer<'_>) -> Result {
	let name = server_name!("outage.invalid");
	let stub = peer.address.to_string();

	peer.lapsed(name, &stub, Duration::from_mins(20))?;
	peer.set(Site::Down);

	assert_eq!(peer.version(name).await?.0, stub);
	peer.assert_route(name, &stub, Duration::from_mins(20))
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_removed_file_undoes_the_delegation(peer: &Peer<'_>) -> Result {
	let name = server_name!("removed.invalid");

	peer.assert_falls_back(name, Duration::from_mins(20), Site::Gone)
		.await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_route_too_old_is_not_kept(peer: &Peer<'_>) -> Result {
	let name = server_name!("ancient.invalid");

	peer.assert_falls_back(name, Duration::from_hours(49), Site::Down)
		.await?;

	// This one grows too old while the site takes its time to fail.
	let name = server_name!("aging.invalid");
	let age = Duration::from_hours(48).saturating_sub(Duration::from_secs(1));

	peer.assert_falls_back(name, age, Site::Late)
		.await
}

#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_falls_back(&self, name: &ServerName, age: Duration, site: Site) -> Result {
	self.lapsed(name, &self.address.to_string(), age)?;
	self.set(site);
	self.version(name).await?;

	assert_eq!(self.tunnel(), format!("{name}:8448"));
	self.assert_route(name, name.as_str(), Duration::from_mins(5))
		.await
}

/// The file names a new delegate that cannot be looked up, since its first
/// label is too long for DNS. The old one is not used for want of another.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_route_ruled_out_is_not_left_behind(peer: &Peer<'_>) -> Result {
	let name = server_name!("ruled-out.invalid");
	let delegated = format!("{}.invalid", "a".repeat(64));

	peer.lapsed(name, &peer.address.to_string(), Duration::from_mins(20))?;
	peer.set(file(&delegated));
	peer.version(name)
		.await
		.expect_err("the delegate cannot be looked up");

	let cache = &peer.services.resolver.cache;

	assert!(!cache.has_destination(name).await, "the old route is still used");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_missing_file_is_asked_for_again_soon(peer: &Peer<'_>) -> Result {
	let name = server_name!("missing.invalid");

	peer.set(Site::Gone);
	peer.version(name).await?;
	peer.assert_route(name, "missing.invalid", Duration::from_mins(5))
		.await?;

	peer.lapsed(name, "missing.invalid", Duration::from_hours(3))?;
	peer.version(name).await?;
	peer.assert_route(name, "missing.invalid", HOUR)
		.await
}

/// A site that never answers holds up one request alone.
///
/// The one that asks for the file gives up. The kept route was stored before it
/// asked, so those after it are sent there without asking.
#[tracing::instrument(level = "debug", skip_all)]
async fn a_kept_route_serves_while_the_site_hangs(peer: &Peer<'_>) -> Result {
	let name = server_name!("hangs.invalid");
	let stub = peer.address.to_string();

	peer.lapsed(name, &stub, Duration::from_mins(20))?;
	peer.set(Site::Hangs);

	timeout(Duration::from_secs(1), peer.version(name))
		.await
		.expect_err("the site never answers");

	let asked = peer.record(|record| record.asked);
	let sent = timeout(Duration::from_secs(5), peer.version(name)).await;

	assert_eq!(sent.expect("the kept route is used")?.0, stub);
	assert_eq!(peer.record(|record| record.asked), asked, "the file was asked for again");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn a_file_is_read_up_to_its_limits(peer: &Peer<'_>) -> Result {
	let stub = peer.address.to_string();
	let within = [
		(server_name!("large.invalid"), MAX_SIZE, 0),
		(server_name!("moved.invalid"), 0, MAX_REDIRECTS),
	];

	for (name, size, redirects) in within {
		peer.set(sized(&stub, size, redirects));

		assert_eq!(peer.version(name).await?.0, stub);
	}

	let beyond = [
		(server_name!("larger.invalid"), MAX_SIZE.saturating_add(1), 0),
		(server_name!("astray.invalid"), 0, MAX_REDIRECTS.saturating_add(1)),
	];

	for (name, size, redirects) in beyond {
		peer.set(sized(&stub, size, redirects));

		peer.version(name).await?;

		assert_eq!(peer.tunnel(), format!("{name}:8448"));
	}

	let name = server_name!("outgrown.invalid");
	let site = sized(&stub, MAX_SIZE.saturating_add(1), 0);

	peer.assert_falls_back(name, Duration::from_mins(20), site)
		.await
}

fn file(delegated: &str) -> Site { sized(delegated, 0, 0) }

/// A delegation padded to `size` bytes, behind a number of redirects.
///
/// The padding is trailing space, which leaves the JSON valid.
fn sized(delegated: &str, size: usize, redirects: usize) -> Site {
	let body = json!({ "m.server": delegated }).to_string();

	Site::File {
		body: format!("{body:<size$}"),
		redirects,
	}
}

#[implement(Peer, params = "<'_>")]
fn stub(&self, host: &str, left: Duration, age: Duration) -> Result<CachedDest> {
	let now = SystemTime::now();
	let route = CachedDest {
		dest: FedDest::Literal(self.address),
		host: host.into(),
		expire: now.checked_add(left).unwrap_or(now),
		since: timepoint_ago(age)?,
		srv: false,
	};

	Ok(route)
}

#[implement(Peer, params = "<'_>")]
fn store(&self, name: &ServerName, route: &CachedDest) {
	self.services
		.resolver
		.cache
		.set_destination(name, route);
}

/// Sends a request to the server.
///
/// It returns the host and protocol the request arrived with.
#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn version(&self, name: &ServerName) -> Result<(String, Version)> {
	self.services
		.federation
		.execute(name, VersionRequest {})
		.await?;

	Ok(self.sent())
}

#[implement(Peer, params = "<'_>")]
fn sent(&self) -> (String, Version) {
	self.record(|record| record.sent.pop())
		.expect("the request arrived")
}

#[implement(Peer, params = "<'_>")]
fn set(&self, site: Site) { self.record(|record| record.site = site); }

#[implement(Peer, params = "<'_>")]
fn tunnel(&self) -> String {
	self.record(|record| record.tunnels.pop())
		.expect("a tunnel was opened")
}

#[implement(Peer, params = "<'_>")]
#[inline]
fn record<T>(&self, read: impl FnOnce(&mut Record) -> T) -> T { self.remote.record(read) }

#[implement(Peer, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn assert_route(&self, name: &ServerName, host: &str, lapses: Duration) -> Result {
	let route = self
		.services
		.resolver
		.cache
		.get_destination(name)
		.await?;

	let left = route
		.expire
		.duration_since(SystemTime::now())
		.unwrap_or_default();

	let expected = lapses.saturating_sub(MINUTE)..=lapses.saturating_add(MINUTE);

	assert_eq!(route.host.as_str(), host);
	assert!(expected.contains(&left), "{name}: {left:?}");

	Ok(())
}

#[implement(Peer, params = "<'_>")]
fn lapsed(&self, name: &ServerName, host: &str, age: Duration) -> Result {
	let route = self.stub(host, Duration::ZERO, age)?;

	self.store(name, &route);
	Ok(())
}

impl Remote {
	fn record<T>(&self, read: impl FnOnce(&mut Record) -> T) -> T {
		read(&mut self.0.lock().expect("record is not poisoned"))
	}
}

async fn answer(State(remote): State<Remote>, request: Request) -> Response {
	let uri = request.uri();
	let path = uri.path();

	if path == WELL_KNOWN {
		return well_known(&remote, None).await;
	}

	if let Some(hop) = path.strip_prefix("/hop/") {
		return well_known(&remote, hop.parse().ok()).await;
	}

	let host = named_host(uri, request.headers().get(HOST));

	remote.record(|record| record.sent.push((host, request.version())));
	Json(json!({ "server": { "name": "stub", "version": "0" } })).into_response()
}

async fn well_known(remote: &Remote, hop: Option<usize>) -> Response {
	let site = remote.record(|record| {
		record.asked = record.asked.saturating_add(1);
		record.site.clone()
	});

	match site {
		| Site::Down => StatusCode::SERVICE_UNAVAILABLE.into_response(),
		| Site::Gone => StatusCode::NOT_FOUND.into_response(),
		| Site::Hangs => pending().await,
		| Site::File { body, redirects } => redirected(body, hop.unwrap_or(redirects)),
		| Site::Late => {
			sleep(LATE).await;
			StatusCode::SERVICE_UNAVAILABLE.into_response()
		},
	}
}

fn redirected(body: String, hops: usize) -> Response {
	let Some(left) = hops.checked_sub(1) else {
		return ([(CACHE_CONTROL, "max-age=600")], body).into_response();
	};

	(StatusCode::FOUND, [(LOCATION, format!("/hop/{left}"))]).into_response()
}

fn named_host(uri: &Uri, header: Option<&HeaderValue>) -> String {
	let header = header.map(|host| host.to_str().expect("host is text").to_owned());

	match (uri.authority(), header) {
		| (Some(authority), None) => authority.to_string(),
		| (None, Some(header)) => header,
		| (authority, header) => format!("{authority:?} beside {header:?}"),
	}
}

fn tunnels(
	services: &Services,
	listener: TcpListener,
	stub: SocketAddr,
	remote: Remote,
) -> Result<Stub> {
	listener.set_nonblocking(true)?;

	let mut relay = Stub::new();

	relay.spawn_on(relayed(listener, stub, remote), services.server.runtime());
	Ok(relay)
}

async fn relayed(listener: TcpListener, stub: SocketAddr, remote: Remote) -> io::Result<()> {
	let listener = TokioTcpListener::from_std(listener)?;
	let mut open = JoinSet::new(); // aborts the tunnels with the relay

	loop {
		let (client, _) = listener.accept().await?;

		open.spawn(tunnel(client, stub, remote.clone()));
	}
}

async fn tunnel(client: TcpStream, stub: SocketAddr, remote: Remote) -> io::Result<()> {
	let mut client = BufReader::new(client);
	let mut head = String::new();

	while !head.ends_with("\r\n\r\n") {
		if client.read_line(&mut head).await? == 0 {
			return Ok(());
		}
	}

	let target = head
		.split(' ')
		.nth(1)
		.unwrap_or_default()
		.to_owned();

	let mut server = TcpStream::connect(stub).await?;

	remote.record(|record| record.tunnels.push(target));
	client
		.write_all(b"HTTP/1.1 200 OK\r\n\r\n")
		.await?;
	copy_bidirectional(&mut client, &mut server)
		.await
		.map(drop)
}
