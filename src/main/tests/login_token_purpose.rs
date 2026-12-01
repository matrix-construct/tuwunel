#![cfg(test)]
#![cfg(feature = "oidc")]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

mod fixture;

use std::{borrow::Cow, time::Duration};

use reqwest::{
	Client, Response, StatusCode, Url,
	header::{COOKIE, LOCATION, SET_COOKIE},
	redirect::Policy,
};
use serde_json::{Map, Value, from_value, json};
use tuwunel_core::{
	Result, err,
	ruma::{OwnedUserId, UserId},
	utils::BoolExt,
};
use tuwunel_service::{Services, users::Register};

use self::fixture::boot;

/// Each case runs against this server, at this address, with a client that
/// does not follow redirects, so a case reads each redirect's `Location`
/// itself.
#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

const PASSWORD: &str = "login-token-purpose-password";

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

async fn get_token_at_account_page(site: Site<'_>) -> Result {
	let user = register(site, "purposeclient").await?;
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
	let user = register(site, "purposesession").await?;
	let client_id = register_client(site).await?;
	let user_code = site
		.services
		.oauth
		.get_server()?
		.create_device_grant(&client_id, "openid")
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
	let user = register(site, "purposeaccount").await?;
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

async fn register(site: Site<'_>, localpart: &str) -> Result<OwnedUserId> {
	let user = UserId::parse_with_server_name(localpart, site.services.globals.server_name())?;

	site.services
		.users
		.full_register(Register {
			user_id: Some(&user),
			password: Some(PASSWORD),
			..Default::default()
		})
		.await?;

	Ok(user)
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
