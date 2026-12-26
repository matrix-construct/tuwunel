//! The username availability and token validity checks against the
//! registration gate.
//!
//! A caller who cannot register a name must learn nothing about one, so while
//! registration is closed to it a taken, a deactivated, a free, an invalid and
//! a forbidden name all get the one refusal `POST /register` gives. The same
//! refusal applies to registration token checks.

use futures::future::join_all;
use reqwest::{Error as ReqwestError, RequestBuilder, Response};
use serde_json::{Value, json};
use tuwunel_core::{Config, Result, itertools::Itertools, ruma::UserId};
use tuwunel_service::Services;

use super::{
	BRIDGE, BRIDGE_TOKEN, Bridge, Client, OWNER_TOKEN, POOL_CAP,
	appservice::register_appservice_with_exclusivity, boot, config::amend, register,
	register_appservice,
};

type Answer = (u16, Value);

const GONE_TOKEN: &str = "appservice-user-join-gone-account-token";
const SHARED_TOKEN: &str = "appservice-user-join-shared-token";
const REGISTRATION_TOKEN: &str = "appservice-user-join-registration-token";

/// An appservice claiming a namespace it does not hold exclusively.
///
/// Its own free names read available to it, where the bridge's read reserved.
const SHARED: Bridge<'static> = Bridge {
	id: "appservice-user-join-shared",
	token: SHARED_TOKEN,
	sender_localpart: "join_shared",
	users: Some("^@shared_.*:.*$"),
	aliases: None,
};

const OPTIONS: [&str; 5] = [
	"logging.enable=false",
	POOL_CAP,
	"registration.forbidden_usernames=[\"^forbidden$\"]",
	"registration.token=\"appservice-user-join-registration-token\"",
	"registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse=true",
];

/// An account, a deactivated account, a free name, an invalid name and a
/// forbidden one.
const NAMES: [&str; 5] = ["owner", "gone", "free", "not a name", "forbidden"];

/// Every name gets one refusal while registration is closed to the caller.
///
/// That holds while registration is disabled and then while it is open only to
/// other kinds of login, on both API versions, with no token and with a user's.
/// An appservice's token still gets each name's own answer, a free name in its
/// shared namespace included, and once registration opens an anonymous caller
/// gets a taken name's and a free name's own answers. The token validity check
/// follows the same rule.
///
/// Once registration is open, a user ID on another server is an invalid
/// username whether or not this server has seen that user. Both routes refuse a
/// forbidden name in capitals and as a full user ID too, though emergency mode
/// lets it through `POST /register`.
#[test]
fn refused_alike_while_registration_is_closed() -> Result {
	boot("appservice-user-join-available", OPTIONS, exercise)
}

async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "owner", OWNER_TOKEN).await?;

	let gone = register(services, "gone", GONE_TOKEN).await?;

	services.users.deactivate_account(&gone).await?;
	register_appservice(services, &BRIDGE).await?;
	register_appservice_with_exclusivity(services, &SHARED, false).await?;

	let ask = |token, name| available(services, base, "v3", token, name);
	let bridge = Some(BRIDGE_TOKEN);
	let shared = Some(SHARED_TOKEN);
	let free = (200, json!({ "available": true }));
	let valid = (200, json!({ "valid": true }));
	let in_use = refusal(400, "M_USER_IN_USE", "User ID is not available.");
	let outside = refusal(400, "M_EXCLUSIVE", "Username is not in an appservice namespace.");
	let reserved = refusal(400, "M_EXCLUSIVE", "Username is reserved by an appservice.");
	let elsewhere = refusal(400, "M_INVALID_USERNAME", "Username names another server.");

	refused_alike(services, base, "Registration has been disabled.").await?;

	assert_eq!(ask(shared, "shared_free").await?, free, "a free name in a shared namespace");
	assert_eq!(token_validity(services, base, bridge).await?, valid, "an appservice's check");

	// An exclusive namespace answers even its own appservice that a name is reserved.
	assert_eq!(ask(bridge, "join_bot").await?, reserved, "the bridge's own free name");
	assert_eq!(ask(bridge, "free").await?, outside, "a free name outside the bridge");

	// No minimum length applies to the password a bridge sends.
	let bot = json!({
		"type": "m.login.application_service",
		"username": "join_bot",
		"password": "abc",
	});

	Client { services, base, token: BRIDGE_TOKEN }
		.post("register", &bot)
		.await?;

	assert_eq!(ask(bridge, "join_bot").await?, in_use, "the bridge's own taken name");

	let original = amend(services, |config| passwordless(opened(config)))?;

	refused_alike(services, base, "Password registration has been disabled.").await?;

	assert_eq!(ask(shared, "shared_free").await?, free, "an appservice, password login off");

	services
		.config
		.replace(opened(Config::clone(&original)))?;

	assert_eq!(ask(None, "owner").await?, in_use, "an account, registration open");
	assert_eq!(ask(None, "free").await?, free, "a free name, registration open");
	assert_eq!(token_validity(services, base, None).await?, valid, "registration open");

	let seen = UserId::parse("@seen:remote.example")?;

	services
		.users
		.create_if_absent(&seen, None, None)
		.await?;

	for name in ["@unseen:remote.example", seen.as_str()] {
		assert_eq!(ask(None, name).await?, elsewhere, "{name}, the availability check");
		assert_eq!(
			register_name(services, base, name).await?,
			elsewhere,
			"{name}, POST /register"
		);
	}

	forbidden_however_spelled(services, base).await
}

/// Asserts that no spelling of a forbidden name gets past either route.
///
/// Emergency mode lifts the check for `POST /register`, which then asks for
/// authentication as it does for any free name.
async fn forbidden_however_spelled(services: &Services, base: &str) -> Result {
	let full = format!("@forbidden:{}", services.globals.server_name());
	let expected = refusal(400, "M_INVALID_USERNAME", "Username is forbidden");

	for name in ["forbidden", "Forbidden", &full] {
		assert_eq!(
			available(services, base, "v3", None, name).await?,
			expected,
			"{name}, the availability check"
		);

		assert_eq!(
			register_name(services, base, name).await?,
			expected,
			"{name}, POST /register"
		);
	}

	amend(services, emergency)?;

	let (status, body) = register_name(services, base, "forbidden").await?;

	assert_eq!(status, 401, "a forbidden name, emergency mode: {body}");

	Ok(())
}

/// Asserts one refusal carrying `message` for every name.
///
/// Each of `NAMES` gets it on both API versions, with no token and with a
/// user's. `POST /register` for a free name and the validity check of the
/// configured registration token get the same answer.
async fn refused_alike(services: &Services, base: &str, message: &str) -> Result {
	let probes = ["v3", "r0"]
		.into_iter()
		.cartesian_product([None, Some(OWNER_TOKEN)])
		.cartesian_product(NAMES)
		.map(|((version, token), name)| available(services, base, version, token, name));

	let answers: Vec<_> = join_all(probes).await.into_iter().try_collect()?;
	let expected = refusal(403, "M_FORBIDDEN", message);

	assert!(answers.iter().all_equal(), "{message:?} differs by name: {answers:#?}");
	assert_eq!(answers.first(), Some(&expected), "the availability check");
	assert_eq!(register_name(services, base, "free").await?, expected, "POST /register");
	assert_eq!(
		token_validity(services, base, None).await?,
		expected,
		"the token validity check"
	);

	Ok(())
}

async fn available(
	services: &Services,
	base: &str,
	version: &str,
	token: Option<&str>,
	username: &str,
) -> Result<Answer> {
	let url = format!("{base}/_matrix/client/{version}/register/available");

	probe(services, &url, ("username", username), token).await
}

async fn token_validity(services: &Services, base: &str, token: Option<&str>) -> Result<Answer> {
	let url = format!("{base}/_matrix/client/v1/register/m.login.registration_token/validity");

	probe(services, &url, ("token", REGISTRATION_TOKEN), token).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn probe(
	services: &Services,
	url: &str,
	query: (&str, &str),
	token: Option<&str>,
) -> Result<Answer> {
	let request = services
		.client
		.clients
		.default
		.get(url)
		.query(&[query]);

	let response = token
		.into_iter()
		.fold(request, RequestBuilder::bearer_auth)
		.send()
		.await
		.map_err(ReqwestError::without_url)?;

	answer(response).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn register_name(services: &Services, base: &str, username: &str) -> Result<Answer> {
	let body = json!({ "username": username, "password": "appservice-user-join-free-password" });
	let response = services
		.client
		.clients
		.default
		.post(format!("{base}/_matrix/client/v3/register"))
		.json(&body)
		.send()
		.await?;

	answer(response).await
}

async fn answer(response: Response) -> Result<Answer> {
	let status = response.status().as_u16();

	let body = response
		.json()
		.await
		.map_err(ReqwestError::without_url)?;

	Ok((status, body))
}

// The server prefixes an error's message with its code.
fn refusal(status: u16, errcode: &str, message: &str) -> Answer {
	(status, json!({ "errcode": errcode, "error": format!("{errcode}: {message}") }))
}

fn opened(mut config: Config) -> Config {
	config.registration.enable = true;
	config
}

fn emergency(mut config: Config) -> Config {
	config.authentication.emergency_password =
		Some("appservice-user-join-emergency-password".to_owned());

	config
}

fn passwordless(mut config: Config) -> Config {
	config.authentication.login.with_password = false;
	config
}
