#![cfg(test)]
#![cfg(feature = "oidc")]

#[expect(
	dead_code,
	reason = "Only registration and listener readiness are shared with the client API harness."
)]
mod client;

mod appservice;

#[path = "fixture/config.rs"]
mod config;
mod fixture;

use std::{borrow::Cow, time::Duration};

use reqwest::{
	Client, Response, StatusCode, Url,
	header::{COOKIE, LOCATION, SET_COOKIE},
	redirect::Policy,
};
use serde_json::{Map, Value, from_value, json};
use tuwunel_core::{Config, Result, err, ruma::UserId, utils::BoolExt};
use tuwunel_service::{
	Services,
	users::{NewDevice, PASSWORD_SENTINEL},
};

use self::{
	appservice::{Bridge, register_appservice},
	client::{PASSWORD, register_account},
	config::amend,
	fixture::boot,
};

/// Each case runs against this server, at this address, with a client that
/// does not follow redirects, so a case reads each redirect's `Location`
/// itself.
#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

/// An access token, and the query naming whom an appservice acts as.
type Caller<'a> = (&'a str, &'a str);

const BRIDGE: Bridge<'static> = Bridge {
	id: "login-token-capability",
	token: "login-token-capability-bridge-access-token",
	sender_localpart: "capability_bridge",
	users: Some("^@capable:.*$"),
	aliases: None,
};

const DEACTIVATE: &str = "org.matrix.account_deactivate";

const PROFILE: &str = "org.matrix.profile";

/// A login token works only at the page it was issued for.
///
/// A token from `get_token` and one a signed-in browser receives for device
/// consent each fail to deactivate the account at the account page, and one
/// the password page issues for the account page fails to sign in at `/login`.
/// Every case runs before any failure is reported.
#[test]
fn login_token_purpose() -> Result {
	let options = [
		"logging.enable=false",
		"well_known.client=\"https://localhost\"",
		"authentication.oidc.native_auth=true",
		"authentication.login.via_token=true",
		"authentication.login.via_existing_session=true",
	];

	boot("login-token-purpose", options, async |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let site = Site { services, base, client: &client };
		let results = [
			get_token_at_account_page(site).await,
			session_token_at_account_page(site).await,
			account_token_at_login(site).await,
		];

		assert!(results.iter().all(Result::is_ok), "{results:#?}");

		Ok(())
	})
}

/// The capability tells each user whether they can get a login token.
///
/// That takes both settings, an account in use, and a way for its user to
/// authenticate again. An account whose password nobody knows has such a way
/// only while JWT sign-in is on. An appservice acting without a device needs JWT
/// sign-in too.
#[test]
fn login_token_capability() -> Result {
	let options = [
		"logging.enable=false",
		"authentication.login.via_token=true",
		"authentication.login.via_existing_session=true",
		"jwt.key=\"login-token-capability-secret\"",
		"jwt.format=\"HMAC\"",
		"jwt.algorithm=\"HS256\"",
	];

	boot("login-token-capability", options, capability)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn capability(services: &Services, base: &str) -> Result {
	let client = Client::new();
	let site = Site { services, base, client: &client };
	let jwt = cfg!(feature = "jwt_login");
	let password_token = signed_in(site, "capable", Some(PASSWORD), None).await?;
	let provided = signed_in(site, "provided", Some(PASSWORD_SENTINEL), Some("jwt")).await?;
	let disabled = signed_in(site, "disabled", None, None).await?;

	register_appservice(services, &BRIDGE).await?;

	let users = [password_token.as_str(), provided.as_str(), disabled.as_str()];

	let expected = [(true, true), (false, false), (false, false)];

	offers(site, "both settings on", users, expected).await?;
	follows_the_device(site, "both settings on", &password_token, false).await?;

	amend(services, |config| with_jwt(config, true))?;

	let expected = [(true, true), (jwt, jwt), (false, jwt)];

	offers(site, "JWT sign-in on", users, expected).await?;
	follows_the_device(site, "JWT sign-in on", &password_token, jwt).await?;

	amend(services, |config| with_login(with_jwt(config, false), false, true))?;
	refuses(site, "token sign-in off", users).await?;

	amend(services, |config| with_login(config, true, false))?;
	refuses(site, "existing sessions off", users).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn signed_in(
	site: Site<'_>,
	localpart: &str,
	password: Option<&str>,
	origin: Option<&str>,
) -> Result<String> {
	let users = &site.services.users;
	let user_id = UserId::parse_with_server_name(localpart, site.services.globals.server_name())?;
	let access_token = format!("login-token-capability-access-token-{localpart}");
	let device = NewDevice {
		access_token: Some(&access_token),
		..Default::default()
	};

	users.create(&user_id, password, origin).await?;
	users.create_device(&user_id, device).await?;

	Ok(access_token)
}

/// Checks each user's capability, and whether the endpoint names them a flow.
///
/// The two differ for an account that is not in use: a flow it can complete
/// still ends in a refusal.
#[tracing::instrument(level = "debug", skip_all)]
async fn offers(
	site: Site<'_>,
	case: &str,
	users: [&str; 3],
	expected: [(bool, bool); 3],
) -> Result {
	for (access_token, (enabled, flow)) in users.into_iter().zip(expected) {
		let caller = (access_token, "");

		told(site, case, caller, enabled).await?;
		names_a_flow(site, case, caller, flow).await?;
	}

	Ok(())
}

/// Checks the answers an appservice gets as a user who has a password.
///
/// With one of the user's devices it is told what the user is. Without one, the
/// endpoint cannot keep a session for the password, which leaves a JWT.
#[tracing::instrument(level = "debug", skip_all)]
async fn follows_the_device(
	site: Site<'_>,
	case: &str,
	password_token: &str,
	without: bool,
) -> Result {
	let (user_id, device_id, _) = site
		.services
		.users
		.find_from_token(password_token)
		.await?;

	let user = format!("?user_id={user_id}");
	let device = format!("{user}&device_id={device_id}");
	let named = (BRIDGE.token, device.as_str());

	told(site, case, named, true).await?;
	names_a_flow(site, case, named, true).await?;
	told(site, case, (BRIDGE.token, &user), without).await
}

/// Checks that a setting closes the endpoint and the capability to everyone.
///
/// The endpoint refuses before it asks for authentication.
#[tracing::instrument(level = "debug", skip_all)]
async fn refuses(site: Site<'_>, case: &str, users: [&str; 3]) -> Result {
	for access_token in users {
		let caller = (access_token, "");

		told(site, case, caller, false).await?;

		let (status, body) = get_token_unproven(site, caller).await?;

		check(
			status == StatusCode::FORBIDDEN && body["errcode"] == "M_FORBIDDEN",
			&format!("{case}: get_token answered {caller:?} with {status}: {body}"),
		)?;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn told(
	site: Site<'_>,
	case: &str,
	(access_token, query): Caller<'_>,
	expected: bool,
) -> Result {
	let capabilities: Value = site
		.client
		.get(format!("{}/_matrix/client/v3/capabilities{query}", site.base))
		.bearer_auth(access_token)
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;

	let enabled = &capabilities["capabilities"]["m.get_login_token"]["enabled"];

	check(
		*enabled == expected,
		&format!("{case}: {access_token}{query} was told {enabled}, expected {expected}"),
	)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn names_a_flow(site: Site<'_>, case: &str, caller: Caller<'_>, expected: bool) -> Result {
	let (status, body) = get_token_unproven(site, caller).await?;
	let offered = body["flows"]
		.as_array()
		.is_some_and(|flows| flows.is_empty().is_false());

	check(
		status == StatusCode::UNAUTHORIZED && offered == expected,
		&format!("{case}: get_token answered {caller:?} with {status}: {body}"),
	)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn get_token_unproven(
	site: Site<'_>,
	(access_token, query): Caller<'_>,
) -> Result<(StatusCode, Value)> {
	let response = site
		.client
		.post(format!("{}/_matrix/client/v1/login/get_token{query}", site.base))
		.bearer_auth(access_token)
		.json(&json!({}))
		.send()
		.await?;

	let status = response.status();

	let body = response.json().await?;

	Ok((status, body))
}

fn with_jwt(mut config: Config, enable: bool) -> Config {
	config.jwt.enable = enable;
	config
}

fn with_login(mut config: Config, via_token: bool, via_existing_session: bool) -> Config {
	config.authentication.login.via_token = via_token;
	config.authentication.login.via_existing_session = via_existing_session;
	config
}

async fn get_token_at_account_page(site: Site<'_>) -> Result {
	let user = register_account(site.services, "purposeclient", PASSWORD).await?;
	let access_token = password_login(site, &user).await?;
	let token = get_token(site, &access_token, &user).await?;
	let status = deactivate(site, &token).await?;
	let active = site.services.users.is_active_local(&user).await;

	check(
		status == StatusCode::FORBIDDEN && active,
		"a get_token token deactivated the account",
	)?;

	let (status, _) = token_login(site, &token).await?;

	check(status == StatusCode::OK, "a get_token token no longer signs in at /login")
}

async fn session_token_at_account_page(site: Site<'_>) -> Result {
	let user = register_account(site.services, "purposesession", PASSWORD).await?;
	let client_id = register_client(site).await?;
	let user_code = site
		.services
		.oauth
		.get_server()?
		.create_device_grant(&client_id, "openid urn:matrix:client:api:*")
		.user_code;

	let fields = [
		("user_code", user_code.as_str()),
		("username", user.localpart()),
		("password", PASSWORD),
	];

	let signed_in = post_form(site, "native", &fields).await?;
	let cookie = session_cookie(&signed_in)?;
	let verified = site
		.client
		.get(format!("{}/_tuwunel/oidc/device", site.base))
		.query(&[("user_code", &user_code)])
		.header(COOKIE, cookie)
		.send()
		.await?;

	let consent = callback(site, &verified)?;
	let token = parameter(&consent, "loginToken");
	let status = deactivate(site, &token).await?;
	let active = site.services.users.is_active_local(&user).await;

	check(
		status == StatusCode::FORBIDDEN && active,
		"a browser session's token deactivated the account",
	)?;

	let status = site.client.get(consent).send().await?.status();

	check(
		status == StatusCode::OK,
		"a browser session's token no longer opens the consent page",
	)
}

async fn account_token_at_login(site: Site<'_>) -> Result {
	let user = register_account(site.services, "purposeaccount", PASSWORD).await?;
	let fields = [("action", PROFILE), ("username", user.localpart()), ("password", PASSWORD)];
	let signed_in = post_form(site, "native", &fields).await?;
	let account = callback(site, &signed_in)?;
	let token = parameter(&account, "loginToken");
	let (status, body) = token_login(site, &token).await?;

	check(
		status == StatusCode::FORBIDDEN && body["errcode"] == "M_FORBIDDEN",
		"an account page token signed in at /login",
	)?;

	let status = site.client.get(account).send().await?.status();

	check(
		status == StatusCode::OK,
		"an account page token no longer opens the account page",
	)
}

async fn password_login(site: Site<'_>, user: &UserId) -> Result<String> {
	let response = site
		.client
		.post(format!("{}/_matrix/client/v3/login", site.base))
		.json(&password(user))
		.send()
		.await?;

	field(response, "access_token").await
}

/// Asks for a login token for the signed-in user.
///
/// The endpoint takes the password again as user-interactive authentication.
async fn get_token(site: Site<'_>, access_token: &str, user: &UserId) -> Result<String> {
	let response = site
		.client
		.post(format!("{}/_matrix/client/v1/login/get_token", site.base))
		.bearer_auth(access_token)
		.json(&json!({ "auth": password(user) }))
		.send()
		.await?;

	field(response, "login_token").await
}

fn password(user: &UserId) -> Value {
	json!({
		"type": "m.login.password",
		"identifier": { "type": "m.id.user", "user": user.localpart() },
		"password": PASSWORD,
	})
}

async fn field(response: Response, name: &str) -> Result<String> {
	let value = response
		.error_for_status()?
		.json::<Map<String, Value>>()
		.await?
		.remove(name)
		.ok_or_else(|| err!("{name} missing from the response"))?;

	from_value(value).map_err(Into::into)
}

async fn deactivate(site: Site<'_>, token: &str) -> Result<StatusCode> {
	let fields = [("action", DEACTIVATE), ("loginToken", token)];
	let response = post_form(site, "account_callback", &fields).await?;

	Ok(response.status())
}

async fn token_login(site: Site<'_>, token: &str) -> Result<(StatusCode, Value)> {
	let response = site
		.client
		.post(format!("{}/_matrix/client/v3/login", site.base))
		.json(&json!({ "type": "m.login.token", "token": token }))
		.send()
		.await?;

	let status = response.status();

	Ok((status, response.json().await?))
}

async fn register_client(site: Site<'_>) -> Result<String> {
	let registration = json!({ "redirect_uris": ["https://client.example/callback"] });

	site.services
		.oauth
		.get_server()?
		.register_client(from_value(registration)?)
		.await
		.map(|registration| registration.client_id)
}

async fn post_form(site: Site<'_>, page: &str, fields: &[(&str, &str)]) -> Result<Response> {
	site.client
		.post(format!("{}/_tuwunel/oidc/{page}", site.base))
		.form(fields)
		.send()
		.await
		.map_err(Into::into)
}

/// Takes the session cookie a password sign-in sets.
///
/// A browser sends back only its name and value, without the attributes.
fn session_cookie(response: &Response) -> Result<&str> {
	response
		.headers()
		.get(SET_COOKIE)
		.and_then(|header| header.to_str().ok())
		.and_then(|header| header.split(';').next())
		.ok_or_else(|| err!("the password sign-in set no session cookie"))
}

/// Readdresses the page a response redirects to at this server.
///
/// Redirects name the configured issuer, where nothing listens.
fn callback(site: Site<'_>, response: &Response) -> Result<Url> {
	let location = response
		.headers()
		.get(LOCATION)
		.and_then(|header| header.to_str().ok())
		.ok_or_else(|| err!("a {} response redirected nowhere", response.status()))?;

	let location = Url::parse(location)?;
	let query = location.query().unwrap_or_default();

	Url::parse(&format!("{}{}?{query}", site.base, location.path())).map_err(Into::into)
}

fn parameter<'a>(url: &'a Url, name: &str) -> Cow<'a, str> {
	url.query_pairs()
		.find(|(key, _)| key == name)
		.map(|(_, value)| value)
		.unwrap_or_default()
}

fn check(holds: bool, failure: &str) -> Result {
	BoolExt::ok_or_else(holds, || err!("{failure}"))
}
