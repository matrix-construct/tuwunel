//! Run one exercise on a server in maintenance mode without a listener.
//!
//! Only a binary declaring it by path compiles it, so the boot fixture's other
//! binaries stay free of its dead code.

use futures::FutureExt;
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::Result;
use tuwunel_service::Services;

use self::database_path::DatabasePath;

#[path = "database_path.rs"]
mod database_path;

/// Boot a maintenance server and remove its database after shutdown.
///
/// Once the exercise returns, every teardown step runs, and the exercise's
/// error takes precedence over teardown errors.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn maintain<'a, Options, Exercise>(
	name: &str,
	options: Options,
	exercise: Exercise,
) -> Result
where
	Options: IntoIterator<Item = &'a str>,
	Exercise: AsyncFnOnce(&Services) -> Result,
{
	let database = DatabasePath(Args::test_database_path(name));
	let args = options
		.into_iter()
		.fold(Args::maintenance_test(&database.0), Args::with_option);

	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let outcome = runtime.block_on(async {
		let services = async_start(&server).await?;
		let outcome = exercise(&services)
			.boxed_local() // size firewall
			.await;

		let shutdown = server.server.shutdown();

		drop(services);

		let running = async_run(&server).await;
		let stop = async_stop(&server).await;

		outcome.and(shutdown).and(running).and(stop)
	});

	drop(runtime);

	outcome
}
