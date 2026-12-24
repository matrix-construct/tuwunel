//! Checks what a worker's outcome does to the supervision of the others.
//!
//! A panicked worker restarts after a delay and a failed one does not, while
//! either way the manager goes on joining the rest.

use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use tokio::{task::yield_now, time::pause};
use tuwunel_core::{Err, Result, config::Figment};

use super::Manager;
use crate::{
	service::{Args, Service},
	test_utils::fixture,
};

struct Scripted {
	script: Script,
	runs: AtomicUsize,
}

enum Script {
	/// Returns an error on the first run and finishes on the next.
	FailsOnce,

	/// Panics on the first run and finishes on the next.
	PanicsOnce,
}

#[async_trait]
impl Service for Scripted {
	fn build(_: &Args<'_>) -> Result<Arc<impl Service>> { Ok(scripted(Script::FailsOnce)) }

	async fn worker(self: Arc<Self>) -> Result {
		let run = self.runs.fetch_add(1, Ordering::Relaxed);

		match self.script {
			| Script::FailsOnce if run == 0 => Err!("scripted failure"),
			| Script::PanicsOnce if run == 0 => {
				// The failure must reach the manager first.
				yield_now().await;
				panic!("scripted panic");
			},
			| _ => Ok(()),
		}
	}

	fn name(&self) -> &'static str {
		match self.script {
			| Script::FailsOnce => "fails_once",
			| Script::PanicsOnce => "panics_once",
		}
	}
}

#[tokio::test]
async fn an_error_leaves_the_other_workers_supervised() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	// Paused only now, so no timeout of the fixture's build fires early.
	pause();

	let manager = Manager::new(&fixture.services);
	let fails = scripted(Script::FailsOnce);
	let panics = scripted(Script::PanicsOnce);
	let services: [Arc<dyn Service>; 2] = [fails.clone(), panics.clone()];
	let mut workers = manager.workers.lock().await;

	for service in &services {
		manager.start_worker(&mut workers, service)?;
	}

	// The supervisor takes this lock for as long as it runs.
	drop(workers);

	manager.worker().await;

	assert_eq!(panics.runs.load(Ordering::Relaxed), 2, "a panicked worker restarts");
	assert_eq!(fails.runs.load(Ordering::Relaxed), 1, "a failed worker does not");

	Ok(())
}

fn scripted(script: Script) -> Arc<Scripted> { Arc::new(Scripted { script, runs: 0.into() }) }
