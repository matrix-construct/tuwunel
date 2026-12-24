use std::{
	fs::{read, write},
	path::Path,
};

use reqwest::Client;
use serde_json::{Value, json};
use tuwunel::Args;
use tuwunel_core::{Result, err};
use tuwunel_service::Services;

use super::{FIRST_USERNAME, SECOND_USERNAME, fixture::boot_with};

/// Names the file holding the claim for the next phase.
///
/// It lies in the database directory, so the database guard removes it too.
const STATE_FILE: &str = "claim-state.json";

#[derive(Clone, Copy)]
pub(super) struct RegistrationConfig {
	pub(super) terms: bool,
	pub(super) token: Option<&'static str>,
}

pub(super) struct Registration {
	pub(super) username: &'static str,
	pub(super) session: String,
}

pub(super) struct ClaimState {
	pub(super) sid: String,
	pub(super) owner: Registration,
	pub(super) loser: Registration,
}

pub(super) fn run_server<T, Exercise>(
	database: &Path,
	harnesses: &[&str],
	config: RegistrationConfig,
	exercise: Exercise,
) -> Result<T>
where
	Exercise: AsyncFnOnce(&Services, Client, String) -> Result<T>,
{
	let configure_server = |args, _| configure(args, config);

	boot_with(database, harnesses, configure_server, async |services, base| {
		let client = Client::builder()
			.pool_max_idle_per_host(0)
			.build()?;

		exercise(services, client, base.to_owned()).await
	})
}

fn configure(mut args: Args, config: RegistrationConfig) -> Args {
	args.option.extend([
		// The test starts multiple servers, so none may claim global tracing.
		"logging.enable=false".to_owned(),
		"well_known.client=\"https://localhost\"".to_owned(),
		"smtp.connection_uri=\"smtp://127.0.0.1:1\"".to_owned(),
		"smtp.sender=\"Tests <test@example.test>\"".to_owned(),
		"smtp.require_email_for_registration=true".to_owned(),
		"registration.enable=true".to_owned(),
	]);

	if config.terms {
		args.option.extend([
			"registration_terms.test.version=\"1\"".to_owned(),
			"registration_terms.test.translations.en.name=\"Test terms\"".to_owned(),
			"registration_terms.test.translations.en.url=\"https://example.test/terms\""
				.to_owned(),
		]);
	}

	if let Some(token) = config.token {
		args.option
			.push(format!("registration.token={token:?}"));
	}

	args
}

pub(super) fn write_claim_state(database: &Path, claim: &ClaimState) -> Result {
	let state = claim_state_json(claim);

	write(database.join(STATE_FILE), serde_json::to_vec(&state)?)?;

	Ok(())
}

pub(super) fn read_claim_state(database: &Path) -> Result<ClaimState> {
	let state = serde_json::from_slice(&read(database.join(STATE_FILE))?)?;

	claim_state_from_json(&state)
}

fn claim_state_json(claim: &ClaimState) -> Value {
	json!({
		"sid": claim.sid,
		"owner": {
			"username": claim.owner.username,
			"session": claim.owner.session,
		},
		"loser": {
			"username": claim.loser.username,
			"session": claim.loser.session,
		},
	})
}

fn claim_state_from_json(value: &Value) -> Result<ClaimState> {
	let sid = json_string(value, "sid")?.to_owned();
	let owner = registration_from_json(
		value
			.get("owner")
			.ok_or_else(|| err!("child claim state omitted owner: {value}"))?,
	)?;

	let loser = registration_from_json(
		value
			.get("loser")
			.ok_or_else(|| err!("child claim state omitted loser: {value}"))?,
	)?;

	Ok(ClaimState { sid, owner, loser })
}

fn registration_from_json(value: &Value) -> Result<Registration> {
	let username = match json_string(value, "username")? {
		| FIRST_USERNAME => FIRST_USERNAME,
		| SECOND_USERNAME => SECOND_USERNAME,
		| username => return Err(err!("unexpected child registration username: {username}")),
	};

	let session = json_string(value, "session")?.to_owned();

	Ok(Registration { username, session })
}

fn json_string<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
	value
		.get(field)
		.and_then(Value::as_str)
		.ok_or_else(|| err!("child claim state omitted {field}: {value}"))
}
