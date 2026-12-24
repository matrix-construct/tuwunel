//! Reloadable homeserver configuration.
//!
//! The service exposes the active configuration and replaces it after validation.
//! Reloads replay the startup sources so command-line paths and overrides remain in force.

#[cfg(test)]
mod tests;

#[cfg(all(feature = "systemd", target_os = "linux"))]
use std::borrow::Cow;
use std::{iter::empty, ops::Deref, path::Path, sync::Arc};

use async_trait::async_trait;
#[cfg(all(feature = "systemd", target_os = "linux"))]
use sd_notify::{NotifyState, notify};
#[cfg(all(feature = "systemd", target_os = "linux"))]
use tuwunel_core::itertools::Itertools;
use tuwunel_core::{
	Result, Server,
	config::{Config, check::reload as check_reload},
	err, error, implement,
	utils::BoolExt,
};

/// Provides access to the active configuration and its reload path.
///
/// Values are read through the shared server configuration handle. Reloads publish a
/// replacement only after the new configuration passes the reload checks.
pub struct Service {
	server: Arc<Server>,
	services: Arc<crate::services::OnceServices>,
}

const SIGNAL: &str = "SIGUSR1";

/// Cap on the status reported to the service manager, which displays one line.
#[cfg(all(feature = "systemd", target_os = "linux"))]
const STATUS_MAX: usize = 192;

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			server: args.server.clone(),
			services: args.services.clone(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		let mut signaled = self.server.signal.subscribe();
		while self.server.is_running() {
			tokio::select! {
				() = self.server.until_shutdown() => break,
				signal = signaled.recv() => if signal !=  Ok(SIGNAL) { continue; },
			}

			if let Err(e) = self.handle_reload().await {
				error!(error = %e, "Reload failed");
			}
		}

		Ok(())
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Deref for Service {
	type Target = Arc<Config>;

	#[inline]
	fn deref(&self) -> &Self::Target { &self.server.config }
}

#[implement(Service)]
async fn handle_reload(&self) -> Result {
	// The handshake completes even when reloading is switched off, since the
	// service manager is already waiting on it by the time the signal arrives.
	#[cfg(all(feature = "systemd", target_os = "linux"))]
	NotifyState::monotonic_usec_now()
		.and_then(|monotonic| notify(&[NotifyState::Reloading, monotonic]))
		.inspect_err(|e| error!(%e, "failed to notify systemd of reloading state"))
		.ok();

	let reloaded = self
		.server
		.config
		.configuration
		.reload_signal
		.then_async(|| self.reload(empty()))
		.await
		.transpose();

	// Ready even on failure, since the server keeps serving; the outcome travels
	// in the status string instead.
	#[cfg(all(feature = "systemd", target_os = "linux"))]
	{
		let status: Cow<'_, str> = match &reloaded {
			| Ok(Some(_)) => "Configuration reloaded".into(),
			| Ok(None) => "Configuration reloading is disabled".into(),
			| Err(e) => e.to_string().into(),
		};

		notify(&[NotifyState::Ready, NotifyState::Status(&one_line(&status))])
			.inspect_err(|e| error!(%e, "failed to notify systemd of ready state"))
			.ok();
	};

	reloaded?;

	Ok(())
}

/// The notify protocol delimits assignments by newline and does no escaping, so
/// a status carrying one would be read as further assignments.
#[cfg(all(feature = "systemd", target_os = "linux"))]
fn one_line(status: &str) -> String {
	status
		.split_whitespace()
		.join(" ")
		.chars()
		.take(STATUS_MAX)
		.collect()
}

/// Loads, validates, and publishes a replacement configuration, then forgets
/// the cached identity providers and reloads the appservice registrations.
///
/// The stored startup sources are replayed together with `paths`. A loading or
/// reload validation failure leaves the active configuration unchanged; an
/// appservice refusal leaves the new configuration published and the previous
/// registrations in service. Either error's text says which happened. Each
/// identity provider is configured anew at its next use, after a refusal too.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn reload<'a, I>(&'a self, paths: I) -> Result<Arc<Config>>
where
	I: Iterator<Item = &'a Path>,
{
	// Replay the startup command line so -c paths and -O overrides survive.
	let previous = self
		.server
		.config_sources
		.load(paths)
		.and_then(|raw| Config::new(&raw))
		.and_then(|new| self.replace(new))
		.map_err(|e| err!("Configuration rejected: {e}"))?;

	// The appservice reload may refuse; the new configuration is live by now.
	self.services.oauth.providers.clear().await;

	self.services
		.appservice
		.reload()
		.await
		.map_err(|e| {
			err!("Configuration reloaded, but kept the previous appservice registrations: {e}")
		})?;

	Ok(previous)
}

/// Validates and publishes a replacement configuration.
///
/// The active configuration remains unchanged when reload validation fails.
#[implement(Service)]
pub fn replace(&self, new: Config) -> Result<Arc<Config>> {
	let old = self.server.config.clone();

	check_reload(&old, &new)?;
	self.server.config.update(new)
}
