//! A TLS listener for the stub federation peers some boot tests run.
//!
//! It stands apart from the boot fixture so that only a binary including it
//! compiles it. The certificate is Complement's self-signed one on a loopback
//! address, so the server under test reaches a stub only with
//! `network.http.allow_invalid_tls_certificates` on and loopback off its
//! `network.http.ip_range_denylist`.

use std::{io, net::TcpListener};

use axum::Router;
use axum_server::{from_tcp_rustls, tls_rustls::RustlsConfig};
use tokio::{runtime::Handle, task::JoinSet};
use tuwunel_core::{
	Result,
	ruma::{OwnedServerName, ServerName},
};
use tuwunel_service::Services;

/// Owns the task serving one federation stub.
///
/// Dropping the set aborts the listener task.
pub(crate) type Stub = JoinSet<io::Result<()>>;

/// The boot options under which the server reaches a stub.
///
/// A stub serves a self-signed certificate from a loopback address, so the
/// certificate must be accepted and loopback taken off the denylist.
pub(crate) const OPTIONS: [&str; 2] = [
	"network.http.allow_invalid_tls_certificates=true",
	"network.http.ip_range_denylist=[]",
];

const CERTIFICATE: &str =
	concat!(env!("CARGO_MANIFEST_DIR"), "/../../nix/pkgs/complement/certificate.crt");

const PRIVATE_KEY: &str =
	concat!(env!("CARGO_MANIFEST_DIR"), "/../../nix/pkgs/complement/private_key.key");

/// Serves the app over TLS on the listener, from the server's runtime.
///
/// The stub answers until the caller drops the returned set.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn serve(
	services: &Services,
	listener: TcpListener,
	app: Router,
) -> Result<Stub> {
	let config = tls().await?;

	serve_with(services, listener, app, config)
}

/// The stub's TLS configuration.
///
/// It offers HTTP/2 and HTTP/1.1, so a client that speaks both settles on
/// HTTP/2.
pub(crate) async fn tls() -> Result<RustlsConfig> {
	Ok(RustlsConfig::from_pem_file(CERTIFICATE, PRIVATE_KEY).await?)
}

/// Serves the app as [`serve`] does, with the given TLS configuration.
///
/// A test that needs one protocol alone takes [`tls`] and narrows it.
pub(crate) fn serve_with(
	services: &Services,
	listener: TcpListener,
	app: Router,
	config: RustlsConfig,
) -> Result<Stub> {
	listener.set_nonblocking(true)?;

	let remote = from_tcp_rustls(listener, config)?.serve(app.into_make_service());

	Ok(spawned(remote, services.server.runtime()))
}

/// A stub's server name, the address its listener is bound to.
///
/// Stubs bound to different loopback addresses have different hosts, which a
/// boot option matching on the host can tell apart.
pub(crate) fn server_name(listener: &TcpListener) -> Result<OwnedServerName> {
	Ok(ServerName::parse(listener.local_addr()?.to_string())?)
}

fn spawned<Remote>(remote: Remote, runtime: &Handle) -> Stub
where
	Remote: Future<Output = io::Result<()>> + Send + 'static,
{
	let mut stub = Stub::new();

	stub.spawn_on(remote, runtime);
	stub
}
