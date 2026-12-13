//! Times event appends under the workloads of the append baseline.
//!
//! A run boots a fresh server listening on a loopback port, builds one
//! workload's rooms, starts the clock and prints one line: throughput, latency
//! percentiles, how long each event's count permit was held, and the store's
//! write counts. `APPEND_BENCH_WORKLOAD` names the workload: `busy_room`,
//! `many_rooms`, `large_join`, `large_thread`, `reaction_removal`,
//! `thread_redaction` or `federated_replay`. The server parses the process arguments as its own, so
//! the workload cannot be one of them. With the variable unset or empty the run is skipped, as when
//! `cargo bench` runs every bench target. `APPEND_BENCH_SCALE`, an integer
//! from 1 to 64, multiplies the events `busy_room` and `many_rooms` append;
//! unset, it is 1.

mod busy_room;
mod federated_replay;
mod large_join;
mod large_thread;
mod many_rooms;
mod measure;
mod observe;
mod reaction_removal;
mod room;
mod thread_redaction;

#[path = "../../tests/client/mod.rs"]
mod client;

#[path = "../../tests/client/get.rs"]
mod get;

#[path = "../../tests/client/private_room.rs"]
mod private_room;

#[path = "../../tests/fixture/sign.rs"]
mod sign;

#[expect(
	dead_code,
	reason = "The bench registers the stub and serves it alone."
)]
#[path = "../../tests/appservice/stub.rs"]
mod stub;

use std::{
	env::{VarError, var},
	net::TcpListener,
	ops::RangeInclusive,
	panic::resume_unwind,
	str::FromStr,
	sync::Arc,
};

use futures::{FutureExt, TryFutureExt, future::join};
use tokio::task::JoinSet;
use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
use tuwunel_core::{Err, Error, Result, err};
use tuwunel_service::Services;

use self::{
	busy_room::busy_room, client::wait_until_ready, federated_replay::federated_replay,
	large_join::large_join, large_thread::large_thread, many_rooms::many_rooms,
	reaction_removal::reaction_removal, thread_redaction::thread_redaction,
};

/// The environment variable naming the workload to run.
const WORKLOAD: &str = "APPEND_BENCH_WORKLOAD";

const SCALE: &str = "APPEND_BENCH_SCALE";

const SCALES: RangeInclusive<usize> = 1..=64;

/// Settings every workload shares, after the test defaults.
const OPTIONS: [&str; 7] = [
	// Outbound federation is refused before a queued row is claimed, so it stays queued.
	"federation.enable=false",
	// The appservice and the pushers deliver to the bench's own loopback sinks.
	"network.http.ip_range_denylist=[]",
	// A presence ping on every observed sync would add writes of its own.
	"presence.allow_local=false",
	"presence.allow_outgoing=false",
	// The unrelated user's syncs ask for no long poll, which the default minimum would impose.
	"client.sync.timeout_min=0",
	// Thousands of fixture accounts hash their password at the least cost allowed.
	"authentication.argon2.m_cost=8",
	"authentication.argon2.t_cost=1",
];

#[derive(Clone, Copy)]
enum Workload {
	BusyRoom,
	ManyRooms,
	LargeJoin,
	LargeThread,
	ReactionRemoval,
	ThreadRedaction,
	FederatedReplay,
}

fn main() -> Result {
	let Some(name) = var(WORKLOAD).ok().filter(|name| !name.is_empty()) else {
		eprintln!("append: skipped (set {WORKLOAD} to a workload's name to run it)");

		return Ok(());
	};

	let workload: Workload = name.parse()?;
	let scale = scale()?;

	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let address = listener.local_addr()?;
	let args = Args::default_test(&["fresh", "cleanup"])
		.with_loopback_listener(address.port())
		.with_option("listening=true");

	let args = OPTIONS.into_iter().fold(args, Args::with_option);
	let runtime = Runtime::new(Some(&args))?;
	let server = Server::new(Some(&args), Some(&runtime))?;
	let outcome = runtime.block_on(async {
		let services = async_start(&server).await?;
		let base = format!("http://{address}");

		drop(listener);

		let session = session(&server, &services, &base, workload, scale);
		let (running, outcome) = join(async_run(&server), session).await;

		drop(services);

		async_stop(&server)
			.map(|stopped| stopped.and(running).and(outcome))
			.await
	});

	drop(runtime);

	outcome
}

/// Reads the factor `busy_room` and `many_rooms` multiply their events by.
///
/// Unset, it is 1. Any value that is not an integer from 1 to 64, an empty or
/// non-Unicode one included, fails the run before the server boots.
fn scale() -> Result<usize> {
	match var(SCALE) {
		| Err(VarError::NotPresent) => Ok(1),
		| Ok(text) => parse_scale(&text),
		| Err(error) => Err!("{SCALE} is unreadable: {error}."),
	}
}

fn parse_scale(text: &str) -> Result<usize> {
	text.parse()
		.ok()
		.filter(|scale| SCALES.contains(scale))
		.ok_or_else(|| {
			err!(
				"{SCALE} is {text:?}; expected an integer from {} to {}.",
				SCALES.start(),
				SCALES.end()
			)
		})
}

// The workloads' observers are not Send, and `main` drives this on the
// runtime's own thread.
#[expect(clippy::future_not_send)]
async fn session(
	server: &Server,
	services: &Arc<Services>,
	base: &str,
	workload: Workload,
	scale: usize,
) -> Result {
	// Keep the outcome so a readiness or workload error still reaches shutdown.
	let outcome = wait_until_ready(services, base)
		.and_then(|()| bench(services, base, workload, scale))
		.boxed_local() // size firewall
		.await;

	let shutdown = server.server.shutdown();

	outcome.and(shutdown)
}

async fn bench(services: &Arc<Services>, base: &str, workload: Workload, scale: usize) -> Result {
	let line = match workload {
		| Workload::BusyRoom => busy_room(services, base, scale).await?,
		| Workload::ManyRooms => many_rooms(services, base, scale).await?,
		| Workload::LargeJoin => large_join(services, base).await?,
		| Workload::LargeThread => large_thread(services).await?,
		| Workload::ReactionRemoval => reaction_removal(services).await?,
		| Workload::ThreadRedaction => thread_redaction(services, base).await?,
		| Workload::FederatedReplay => federated_replay(services, base).await?,
	};

	println!("append workload={} {line}", workload.name());

	Ok(())
}

/// Spawns each task on the server's runtime so they run in parallel.
///
/// Dropping the returned set aborts the tasks still running.
pub(crate) fn spawn_all<Tasks, Task>(services: &Services, tasks: Tasks) -> JoinSet<Task::Output>
where
	Tasks: IntoIterator<Item = Task>,
	Task: Future + Send + 'static,
	Task::Output: Send + 'static,
{
	let runtime = services.server.runtime();
	let mut set = JoinSet::new();

	tasks.into_iter().for_each(|task| {
		set.spawn_on(task, runtime);
	});

	set
}

/// Waits for the task of a set holding one, and returns its output.
///
/// A panic in the task is raised again here.
pub(crate) async fn join_one<Output>(mut set: JoinSet<Output>) -> Output
where
	Output: 'static,
{
	set.join_next()
		.map(|joined| {
			joined
				.expect("one task was spawned")
				.unwrap_or_else(|error| resume_unwind(error.into_panic()))
		})
		.await
}

impl Workload {
	fn name(self) -> &'static str {
		match self {
			| Self::BusyRoom => "busy_room",
			| Self::ManyRooms => "many_rooms",
			| Self::LargeJoin => "large_join",
			| Self::LargeThread => "large_thread",
			| Self::ReactionRemoval => "reaction_removal",
			| Self::ThreadRedaction => "thread_redaction",
			| Self::FederatedReplay => "federated_replay",
		}
	}
}

impl FromStr for Workload {
	type Err = Error;

	fn from_str(name: &str) -> Result<Self> {
		match name {
			| "busy_room" => Ok(Self::BusyRoom),
			| "many_rooms" => Ok(Self::ManyRooms),
			| "large_join" => Ok(Self::LargeJoin),
			| "large_thread" => Ok(Self::LargeThread),
			| "reaction_removal" => Ok(Self::ReactionRemoval),
			| "thread_redaction" => Ok(Self::ThreadRedaction),
			| "federated_replay" => Ok(Self::FederatedReplay),
			| _ => Err!(
				"Unknown workload {name:?}; expected busy_room, many_rooms, large_join, \
				 large_thread, reaction_removal, thread_redaction or federated_replay."
			),
		}
	}
}
