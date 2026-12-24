use std::{
	fs::{read, write},
	net::{SocketAddr, TcpListener},
	path::Path,
};

use reqwest::Client;
use tuwunel::Args;
use tuwunel_core::{Err, Result};
use tuwunel_service::Services;

use super::{
	RestartState,
	fixture::{DatabasePath, boot_with},
	phases::{child_phase, run_phases},
	scenarios::{JWT_SECRET, first_phase, second_phase, verify_spent_after_restart},
};

#[derive(Clone, Copy)]
struct ServerConfig {
	smtp_port: u16,
}

/// Names the file holding the state for the next phase.
///
/// It lies in the database directory, so the database guard removes it too.
const STATE_FILE: &str = "restart-state.json";

pub(super) fn run() -> Result {
	if let Some((phase, database)) = child_phase() {
		return match phase.as_str() {
			| "prepare" => prepare_restart_state(&database),
			| "redeem" => redeem_after_restart(&database),
			| "verify" => verify_after_second_restart(&database),
			| _ => Err!("unknown password-reset phase: {phase}"),
		};
	}

	let database = DatabasePath(Args::test_database_path("email-password-reset"));

	run_phases(&database.0, &["prepare", "redeem", "verify"]).map(drop)
}

fn prepare_restart_state(database: &Path) -> Result {
	let (smtp_listener, config) = smtp()?;

	let state = run_server(database, &["fresh"], config, async |services, client, base| {
		first_phase(services, client, base, smtp_listener).await
	})?;

	write_state(database, &state)
}

/// Binds an SMTP listener and configures the server to use its port.
///
/// The listener is held through the phase, so the port stays the test's own.
fn smtp() -> Result<(TcpListener, ServerConfig)> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let smtp_port = listener.local_addr()?.port();

	Ok((listener, ServerConfig { smtp_port }))
}

fn write_state(database: &Path, state: &RestartState) -> Result {
	write(database.join(STATE_FILE), serde_json::to_vec(state)?)?;

	Ok(())
}

fn redeem_after_restart(database: &Path) -> Result {
	let (_smtp_listener, config) = smtp()?;
	let state = read_state(database)?;

	let state = run_server(database, &[], config, async |services, client, base| {
		second_phase(services, client, base, state).await
	})?;

	write_state(database, &state)
}

fn read_state(database: &Path) -> Result<RestartState> {
	let state = read(database.join(STATE_FILE))?;

	Ok(serde_json::from_slice(&state)?)
}

fn verify_after_second_restart(database: &Path) -> Result {
	let (_smtp_listener, config) = smtp()?;
	let state = read_state(database)?;

	run_server(database, &[], config, async |services, client, base| {
		verify_spent_after_restart(services, client, base, state).await
	})
}

fn run_server<T, Exercise>(
	database: &Path,
	harnesses: &[&str],
	config: ServerConfig,
	exercise: Exercise,
) -> Result<T>
where
	Exercise: AsyncFnOnce(&Services, Client, String) -> Result<T>,
{
	let configure = |args: Args, address: SocketAddr| {
		[
			format!("smtp.connection_uri=\"smtp://127.0.0.1:{}\"", config.smtp_port),
			"smtp.forbidden_email_domains=['^example[.]org$']".to_owned(),
			"smtp.sender=\"noreply@example.org\"".to_owned(),
			format!("well_known.client=\"http://{address}\""),
			"jwt.enable=true".to_owned(),
			format!("jwt.key=\"{JWT_SECRET}\""),
			"jwt.format=\"HMAC\"".to_owned(),
			"jwt.algorithm=\"HS256\"".to_owned(),
			"jwt.register_user=false".to_owned(),
		]
		.into_iter()
		.fold(args, Args::with_option)
	};

	boot_with(database, harnesses, configure, async |services, base| {
		let client = Client::builder()
			.pool_max_idle_per_host(0)
			.build()?;

		exercise(services, client, base.to_owned()).await
	})
}
