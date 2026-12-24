//! A plain-HTTP listener for the stand-ins some boot tests run.
//!
//! It stands apart from the boot fixture so that only a binary including it
//! compiles it. Its TLS counterpart serves the stub federation peers.

use std::{io, net::TcpListener};

use axum::Router;
use axum_server::from_tcp;
use tokio::{runtime::Handle, task::JoinSet};
use tuwunel_core::Result;
use tuwunel_service::Services;

/// Owns the task serving one stand-in.
///
/// Dropping the set aborts the listener task.
pub(crate) type Stub = JoinSet<io::Result<()>>;

/// Binds a loopback listener on an ephemeral port, returned with its origin.
///
/// It is bound before the server boots, whose options name the origin, and
/// nonblocking, as [`serve`] needs.
#[tracing::instrument(level = "debug")]
pub(crate) fn loopback() -> Result<(TcpListener, String)> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let origin = format!("http://{}", listener.local_addr()?);

	listener.set_nonblocking(true)?;

	Ok((listener, origin))
}

/// Serves the app over plain HTTP on the listener, from the server's runtime.
///
/// The listener comes from [`loopback`], and the stand-in answers until the
/// caller drops the returned set.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn serve(services: &Services, listener: TcpListener, app: Router) -> Result<Stub> {
	let remote = from_tcp(listener)?.serve(app.into_make_service());

	Ok(spawned(remote, services.server.runtime()))
}

fn spawned<Remote>(remote: Remote, runtime: &Handle) -> Stub
where
	Remote: Future<Output = io::Result<()>> + Send + 'static,
{
	let mut stub = Stub::new();

	stub.spawn_on(remote, runtime);
	stub
}
