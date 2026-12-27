//! Server-boot fixture shared by the integration tests that opt into it.
//!
//! It stands apart from the client harness so that only a binary declaring it
//! compiles it; the harness's other users stay free of its dead code. A
//! binary declaring it also declares the client harness, whose readiness
//! probe the boot awaits.

use std::{
	iter::repeat_with,
	net::{SocketAddr, TcpListener},
	ops::Range,
	path::Path,
};

use futures::{FutureExt, TryFutureExt, future::join};
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{Result, err, utils::rand::index};
use tuwunel_service::Services;

pub(crate) use self::database_path::DatabasePath;
use super::client::wait_until_ready;

mod database_path;

const PORTS: Range<u16> = 20_000..32_000;

const PORT_ATTEMPTS: usize = 100;

/// Boot an isolated server on an ephemeral port; return the exercise's value.
///
/// The database is named for the test and removed afterwards, and `options`
/// apply after, so they can override, the settings every test shares. The
/// exercise starts once the listener answers, and the server shuts down
/// whatever it returns.
pub(crate) fn boot<'a, Options, Exercise, T>(
	name: &str,
	options: Options,
	exercise: Exercise,
) -> Result<T>
where
	Options: IntoIterator<Item = &'a str>,
	Exercise: AsyncFnOnce(&Services, &str) -> Result<T>,
{
	let database = DatabasePath(Args::test_database_path(name));

	boot_at(&database.0, &["fresh", "cleanup"], options, exercise)
}

/// Boot a server on the given database path; return the exercise's value.
///
/// Only the named test harnesses apply and the database is left in place, so a
/// test reopening one database across boots, one process each, names neither
/// `fresh` nor `cleanup` after its first. Otherwise this boots as [`boot`] does.
pub(crate) fn boot_at<'a, Options, Exercise, T>(
	database: &Path,
	harnesses: &[&str],
	options: Options,
	exercise: Exercise,
) -> Result<T>
where
	Options: IntoIterator<Item = &'a str>,
	Exercise: AsyncFnOnce(&Services, &str) -> Result<T>,
{
	boot_with(
		database,
		harnesses,
		move |args, _| options.into_iter().fold(args, Args::with_option),
		exercise,
	)
}

/// Boot a server with arguments derived from the bound listener address.
///
/// `configure` runs after the shared listener settings so it can override them.
/// The base URL uses `https` when the listener serves only TLS.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn boot_with<Configure, Exercise, T>(
	database: &Path,
	harnesses: &[&str],
	configure: Configure,
	exercise: Exercise,
) -> Result<T>
where
	Configure: FnOnce(Args, SocketAddr) -> Args,
	Exercise: AsyncFnOnce(&Services, &str) -> Result<T>,
{
	let listener = reserve_port()?;
	let address = listener.local_addr()?;

	let args = Args::default_test(harnesses)
		.with_database_path(database)
		.with_option(format!("http.listen.address=[\"{}\"]", address.ip()))
		.with_option(format!("http.listen.port={}", address.port()))
		.with_option("listening=true");

	let args = configure(args, address);

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let outcome = runtime.block_on(async {
		let services = async_start(&server).await?;
		let tls = &services.config.tls;
		let scheme = if tls.get_tls_cert_key().is_some() && !tls.dual_protocol {
			"https"
		} else {
			"http"
		};

		let base = format!("{scheme}://{address}");

		drop(listener);

		let session = async {
			let outcome = wait_until_ready(&services, &base)
				.and_then(|()| exercise(&services, &base))
				.boxed_local() // size firewall
				.await;

			let shutdown = server.server.shutdown();

			outcome.and_then(|value| shutdown.map(|()| value))
		};

		let (running, outcome) = join(async_run(&server), session).await;

		drop(services);

		async_stop(&server)
			.await
			.and(running)
			.and(outcome)
	});

	drop(runtime);

	outcome
}

/// Reserves a loopback port below the usual ephemeral range.
///
/// The server binds the port again once the fixture has let go of it. An
/// outgoing connection, or a stub on a port the system picks, is not given one
/// from here in between.
fn reserve_port() -> Result<TcpListener> {
	repeat_with(|| index(PORTS.len()))
		.take(PORT_ATTEMPTS)
		.filter_map(|index| PORTS.clone().nth(index))
		.find_map(|port| TcpListener::bind(("127.0.0.1", port)).ok())
		.ok_or_else(|| err!("no free port among {PORTS:?}"))
}
