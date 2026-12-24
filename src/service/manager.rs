use std::{
	panic::AssertUnwindSafe,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use futures::{FutureExt, TryFutureExt};
use tokio::{
	sync::{Mutex, MutexGuard},
	task::{JoinHandle, JoinSet, yield_now},
	time::sleep,
};
use tuwunel_core::{
	Err, Error, Result, Server, debug, debug::INFO_SPAN_LEVEL, debug_warn, defer, error,
	utils::time, warn,
};

use crate::{Services, service::Service};

pub(crate) struct Manager {
	manager: Mutex<Supervisor>,
	workers: Mutex<Workers>,
	active: AtomicUsize,
	server: Arc<Server>,
	services: Arc<Services>,
}

type Supervisor = Option<JoinHandle<()>>;
type Workers = JoinSet<WorkerResult>;
type WorkerResult = (Arc<dyn Service>, Result);
type WorkersLocked<'a> = MutexGuard<'a, Workers>;

const RESTART_DELAY_MS: u64 = 2500;

#[cfg(test)]
mod tests;

impl Manager {
	pub(super) fn new(services: &Arc<Services>) -> Arc<Self> {
		Arc::new(Self {
			manager: Mutex::new(None),
			workers: Mutex::new(JoinSet::new()),
			active: 0.into(),
			server: services.server.clone(),
			services: services.clone(),
		})
	}

	#[tracing::instrument(
		name = "manager",
		level = INFO_SPAN_LEVEL,
		skip_all,
		fields(
			active = self.active.load(Ordering::Relaxed),
		),
	)]
	pub(super) async fn stop(&self) {
		let Some(manager) = self.manager.lock().await.take() else {
			return;
		};

		debug!("Waiting for service manager...");
		if let Err(e) = manager.await {
			error!("Manager shutdown error: {e:?}");
		}
	}

	#[tracing::instrument(name = "manager", level = "trace", skip_all, err)]
	pub(super) async fn start(self: Arc<Self>) -> Result {
		let mut workers = self.workers.lock().await;

		debug!("Starting service manager...");
		let self_ = self.clone();
		_ = self.manager.lock().await.insert(
			self.server
				.runtime()
				.spawn(async move { self_.worker().await }),
		);

		debug!("Starting service workers...");
		for service in self.services.services() {
			self.start_worker(&mut workers, &service)?;
		}

		yield_now().await;
		debug_assert!(
			self.manager.lock().await.is_some(),
			"Service manager's task must have been installed."
		);

		debug!(
			workers = workers.len(),
			active = self.active.load(Ordering::Relaxed),
			"Spawned service workers...",
		);

		Ok(())
	}

	/// Joins the service workers until the last one ends.
	///
	/// No worker's outcome ends the supervision of the others.
	#[tracing::instrument(
		name = "manager",
		level = INFO_SPAN_LEVEL,
		skip_all,
	)]
	async fn worker(self: &Arc<Self>) {
		let mut workers = self.workers.lock().await;

		while let Some(finished) = workers.join_next().await {
			match finished {
				| Ok((service, Ok(()))) => {
					debug!(name = service.name(), "Service worker finished...");
				},
				| Ok((service, Err(error))) =>
					self.handle_error(&mut workers, &service, &error)
						.await,
				| Err(error) => error!(?error, "Service worker task aborted"),
			}
		}

		debug!("Worker manager finished");
	}

	/// Logs a worker's error and attempts a restart after a panic, unless
	/// shutdown has begun.
	///
	/// An error is not retried. Most workers that return one do a one-time job at
	/// startup, which a second run would repeat on top of what the first left. The
	/// hourly retention sweep then stays off until the next start.
	#[tracing::instrument(
		name = "error",
		level = "error",
		skip_all,
		fields(
			service = ?service.name(),
			active = self.active.load(Ordering::Acquire),
		),
	)]
	async fn handle_error(
		self: &Arc<Self>,
		workers: &mut WorkersLocked<'_>,
		service: &Arc<dyn Service>,
		error: &Error,
	) {
		let name = service.name();
		error!("service {name:?} aborted: {error}");

		if !self.server.is_running() {
			debug_warn!("service {name:?} error ignored on shutdown.");
			return;
		}

		if !error.is_panic() {
			return;
		}

		let delay = Duration::from_millis(RESTART_DELAY_MS);
		warn!(
			delay = ?time::pretty(delay),
			"service {name:?} worker restarting after delay..."
		);

		sleep(delay).await;
		self.start_worker(workers, service)
			.inspect_err(|error| debug!(name, %error, "Service worker not restarted"))
			.ok();
	}

	/// Start the worker in a task for the service.
	fn start_worker(
		self: &Arc<Self>,
		workers: &mut WorkersLocked<'_>,
		service: &Arc<dyn Service>,
	) -> Result {
		if !self.server.is_running() {
			return Err!(
				"Service {:?} worker not starting during server shutdown.",
				service.name()
			);
		}

		debug!(name = service.name(), "Service worker starting...");
		workers.spawn_on(worker(service.clone(), self.clone()), self.server.runtime());

		Ok(())
	}
}

/// Base frame for service worker. This runs in a tokio::task. All errors and
/// panics from the worker are caught and returned cleanly. The JoinHandle
/// should never error with a panic, and if so it should propagate, but it may
/// error with an Abort which the manager should handle along with results to
/// determine if the worker should be restarted.
#[tracing::instrument(
	parent = None,
	level = "trace",
	skip_all,
	fields(
		service = ?service.name(),
		active = mgr.active.load(Ordering::Relaxed),
	),
)]
async fn worker(service: Arc<dyn Service>, mgr: Arc<Manager>) -> WorkerResult {
	mgr.active.fetch_add(1, Ordering::Relaxed);
	defer! {{
		mgr.active.fetch_sub(1, Ordering::Release);
	}};

	let service_ = Arc::clone(&service);
	let result = AssertUnwindSafe(service_.worker())
		.catch_unwind()
		.map_err(Error::from_panic);

	let result = if service.unconstrained() {
		tokio::task::unconstrained(result).await
	} else {
		result.await
	};

	// flattens JoinError for panic into worker's Error
	(service, result.unwrap_or_else(Err))
}
