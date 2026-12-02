use tokio::task::yield_now;
use tuwunel_core::{Err, Result, debug, debug_info, error, implement, info};
#[cfg(feature = "console")]
use tuwunel_core::{
	log::{is_systemd_mode, is_terminal_mode},
	warn,
};

use super::CommandOutput;
#[cfg(feature = "console")]
use super::console::{print, print_err};

pub(super) const SIGNAL: &str = "SIGUSR2";

/// Possibly spawn the terminal console at startup if configured and standard
/// input is a terminal.
#[implement(super::Service)]
#[cfg_attr(not(feature = "console"), expect(clippy::unused_async))]
pub(super) async fn console_auto_start(&self) {
	#[cfg(feature = "console")]
	if self
		.services
		.server
		.config
		.admin
		.console_automatic
	{
		if !is_terminal_mode() {
			warn!("Not starting the admin console: standard input is not a terminal");
			return;
		}

		// Allow more of the startup sequence to execute before spawning
		yield_now().await;
		self.console.start();
	}
}

/// Shutdown the console when the admin worker terminates.
#[implement(super::Service)]
#[cfg_attr(not(feature = "console"), expect(clippy::unused_async))]
pub(super) async fn console_auto_stop(&self) {
	#[cfg(feature = "console")]
	self.console.close().await;
}

/// Execute admin commands after startup
#[implement(super::Service)]
pub async fn startup_execute(&self) -> Result {
	// List of commands to execute
	let commands = &self.services.server.config.admin.execute;

	// Determine if we're running in smoketest-mode which will change some behaviors
	let smoketest = self.services.server.config.test.contains("smoke");

	// When true, errors are ignored and startup continues.
	let errors = !smoketest
		&& self
			.services
			.server
			.config
			.admin
			.execute_errors_ignore;

	for (i, command) in commands.iter().enumerate() {
		if let Err(e) = self.execute_command(i, command.clone()).await
			&& !errors
		{
			return Err(e);
		}

		yield_now().await;
	}

	// The smoketest functionality is placed here for now and simply initiates
	// shutdown after all commands have executed.
	if smoketest {
		debug_info!("Smoketest mode. All commands complete. Shutting down now...");
		self.services
			.server
			.shutdown()
			.inspect_err(error::inspect_log)
			.expect("Error shutting down from smoketest");
	}

	Ok(())
}

/// Execute admin commands after signal
#[implement(super::Service)]
pub(super) async fn signal_execute(&self) -> Result {
	// List of commands to execute
	let commands = self
		.services
		.server
		.config
		.admin
		.signal_execute
		.clone();

	// When true, errors are ignored and execution continues.
	let ignore_errors = self
		.services
		.server
		.config
		.admin
		.execute_errors_ignore;

	for (i, command) in commands.iter().enumerate() {
		if let Err(e) = self.execute_command(i, command.clone()).await
			&& !ignore_errors
		{
			return Err(e);
		}

		yield_now().await;
	}

	Ok(())
}

/// Execute one admin command after startup or signal
#[implement(super::Service)]
async fn execute_command(&self, i: usize, command: String) -> Result {
	debug!("Execute command #{i}: executing {command:?}");

	match self.command_in_place(command.into()).await {
		| Ok(Some(output)) => Self::execute_command_output(i, &output),
		| Err(output) => Self::execute_command_error(i, &output),
		| Ok(None) => {
			info!("Execute command #{i} completed (no output).");
			Ok(())
		},
	}
}

#[implement(super::Service)]
fn execute_command_output(i: usize, content: &CommandOutput) -> Result {
	#[cfg(feature = "console")]
	if interactive() {
		print(content.as_str());
		return Ok(());
	}

	info!("Execute command #{i} completed:\n{:#}", content.as_str());
	Ok(())
}

#[implement(super::Service)]
fn execute_command_error(i: usize, content: &CommandOutput) -> Result {
	#[cfg(feature = "console")]
	if interactive() {
		print_err(content.as_str());
		return Err!("Execute command #{i} failed.");
	}

	Err!(error!("Execute command #{i} failed:\n{:#}", content.as_str()))
}

/// Reports whether a command's result is printed rather than logged.
///
/// A service's result is logged so the journal records it at its own priority.
#[cfg(feature = "console")]
fn interactive() -> bool { is_terminal_mode() && !is_systemd_mode() }
