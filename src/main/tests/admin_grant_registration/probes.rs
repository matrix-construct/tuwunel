use std::{
	fs::{create_dir_all, remove_file, write},
	path::Path,
	time::SystemTime,
};

use reqwest::{
	Client, Error as ReqwestError, RequestBuilder, Response, StatusCode, redirect::Policy,
};
use serde_json::{Value, json};
use tuwunel::Args;
use tuwunel_core::{
	Result,
	ruma::{OwnedUserId, UserId},
};
use tuwunel_service::{
	Services,
	oauth::server::{AUTH_REQUEST_LIFETIME, AuthRequest},
	registration_tokens::TokenExpires,
};

use super::{MembershipState, boot, fixture::DatabasePath, member, register};

const PASSWORD: &str = "registration-test-password";
const SHORT: &str = "seven77";
const TOKEN: &str = "admin-name-one-use";
const REQ_ID: &str = "registration-test";
const CONSENT: &str =
	"registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse=true";

const OPTIONS: [&str; 8] = [
	"admin.room.create=true",
	"registration.grant_admin_to_first_user=true",
	"logging.enable=false",
	"registration.enable=true",
	"registration.forbidden_usernames=[\"^barred$\"]",
	CONSENT,
	"well_known.client=\"https://localhost\"",
	"authentication.oidc.native_auth=true",
];

#[test]
fn registration_refuses_before_uiaa_and_preserves_token() -> Result {
	boot("admin-name-register", OPTIONS, uiaa)
}

#[test]
fn native_registration_refuses_before_spending_token() -> Result {
	boot("admin-name-native", OPTIONS, native)
}

/// A token file that yields no token still has `/register` ask for one.
///
/// Consent to open registration leaves that requirement in force. A token an
/// administrator issued still works, and one written to the file counts without
/// a reload.
#[test]
fn registration_asks_for_a_token_the_file_does_not_yield() -> Result {
	for consent in [None, Some(CONSENT)] {
		let name = format!("blank-token-file-register-{}", consent.is_some());

		boot_blank(&name, consent.as_slice(), blank_register)?;
	}

	Ok(())
}

/// The built-in page asks for a token its file does not yield, too.
///
/// The refusal claims nothing, so the sign-in can still go to a provider, or be
/// finished here once the file holds a token.
#[cfg(feature = "oidc")]
#[test]
fn native_registration_asks_for_a_token_the_file_does_not_yield() -> Result {
	let options = [
		"well_known.client=\"https://localhost\"",
		"authentication.oidc.native_auth=true",
	];

	boot_blank("blank-token-file-native", &options, blank_native)
}

/// Boot with registration on and a token file of one newline as its only token.
///
/// The exercise is handed the file's path.
fn boot_blank<Exercise>(name: &str, options: &[&str], exercise: Exercise) -> Result
where
	Exercise: AsyncFnOnce(&Services, &str, &Path) -> Result,
{
	let directory = DatabasePath(Args::test_database_path(format!("{name}-file")));
	let file = directory.0.join("tokens");
	let token_file = format!("registration.token_file='{}'", file.display());

	create_dir_all(&directory.0)?;
	write(&file, "\n")?;

	let options = ["logging.enable=false", "registration.enable=true", &token_file]
		.into_iter()
		.chain(options.iter().copied());

	boot(name, options, async |services, base| exercise(services, base, &file).await)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn blank_register(services: &Services, base: &str, file: &Path) -> Result {
	const FILE_TOKEN: &str = "from-the-token-file";

	let client = Client::new();
	let url = format!("{base}/_matrix/client/v3/register");

	asks_for_token(services, &client, &url).await?;
	assert!(!valid(&client, base, FILE_TOKEN).await?);

	remove_file(file)?;
	asks_for_token(services, &client, &url).await?;

	issue(services).await?;
	post_json(&client, &url, &with_token("issued", TOKEN), StatusCode::OK).await?;
	asks_for_token(services, &client, &url).await?;

	write(file, FILE_TOKEN)?;
	assert!(valid(&client, base, FILE_TOKEN).await?);
	post_json(&client, &url, &with_token("filed", FILE_TOKEN), StatusCode::OK).await?;

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn asks_for_token(services: &Services, client: &Client, url: &str) -> Result {
	let user = local(services, "walk-in")?;
	let body = json!({
		"username": user.localpart(),
		"password": PASSWORD,
		"auth": {"type": "m.login.dummy"},
	});

	offers(client, url, &body, "m.login.registration_token").await?;
	assert!(!services.users.exists(&user).await);

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn offers(client: &Client, url: &str, body: &Value, stage: &str) -> Result {
	let response = post_json(client, url, body, StatusCode::UNAUTHORIZED).await?;

	assert_eq!(response["flows"], json!([{"stages": [stage]}]));

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn valid(client: &Client, base: &str, token: &str) -> Result<bool> {
	let path = "_matrix/client/v1/register/m.login.registration_token/validity";
	let request = client.get(format!("{base}/{path}?token={token}"));
	let response: Value = send(request, StatusCode::OK)
		.await?
		.json()
		.await
		.map_err(ReqwestError::without_url)?;

	Ok(response["valid"]
		.as_bool()
		.expect("a boolean verdict"))
}

fn with_token(username: &str, token: &str) -> Value {
	json!({
		"username": username,
		"password": PASSWORD,
		"auth": {"type": "m.login.registration_token", "token": token},
	})
}

#[cfg(feature = "oidc")]
#[tracing::instrument(level = "debug", skip_all)]
async fn blank_native(services: &Services, base: &str, file: &Path) -> Result {
	pending_request(services)?;

	let client = Client::builder()
		.redirect(Policy::none())
		.build()?;

	let url = format!("{base}/_tuwunel/oidc/native");
	let fresh = local(services, "fresh")?;
	let response = post_form(&client, &url, "fresh", StatusCode::FORBIDDEN).await?;
	let text = response.text().await?;

	assert!(text.contains("name=\"registration_token\""), "{text}");
	assert!(!services.users.exists(&fresh).await);

	let pending = services
		.oauth
		.get_server()?
		.peek_auth_request(REQ_ID)
		.await?;

	assert!(!pending.local_auth_selected);

	write(file, TOKEN)?;
	post_form(&client, &url, "fresh", StatusCode::SEE_OTHER).await?;
	assert!(services.users.exists(&fresh).await);

	Ok(())
}

async fn uiaa(services: &Services, base: &str) -> Result {
	prepare(services).await?;

	let client = Client::new();
	let url = format!("{base}/_matrix/client/v3/register");

	for (name, status) in [("ghost", StatusCode::BAD_REQUEST), ("fresh", StatusCode::OK)] {
		let available = client
			.get(format!("{url}/available"))
			.query(&[("username", name)]);

		let response: Value = send(available, status).await?.json().await?;

		assert_eq!(response["errcode"] == "M_USER_IN_USE", name == "ghost", "{response}");
	}

	let body = json!({"username": "ghost", "password": PASSWORD});
	let response = post_json(&client, &url, &body, StatusCode::BAD_REQUEST).await?;

	assert_eq!(response["errcode"], "M_USER_IN_USE");
	assert!(response.get("session").is_none());
	unspent(services).await;

	let body = json!({
		"username": "ghost",
		"password": PASSWORD,
		"auth": {"type": "m.login.registration_token", "token": TOKEN},
	});

	let response = post_json(&client, &url, &body, StatusCode::BAD_REQUEST).await?;

	assert_eq!(response["errcode"], "M_USER_IN_USE");
	unspent(services).await;

	let body = json!({"username": "ghost", "password": SHORT});
	let response = post_json(&client, &url, &body, StatusCode::BAD_REQUEST).await?;

	assert_eq!(response["errcode"], "M_USER_IN_USE", "the name is refused first");

	let stage = json!({"type": "m.login.registration_token", "token": TOKEN});
	let body = json!({"username": "fresh", "password": SHORT});

	refuses_short(services, &client, &url, &body).await?;

	let body = json!({"username": "fresh", "password": SHORT, "auth": stage});

	refuses_short(services, &client, &url, &body).await?;
	offers(&client, &url, &json!({"username": "fresh"}), "m.login.registration_token").await?;

	let body = json!({"username": "fresh", "password": PASSWORD});
	let response = post_json(&client, &url, &body, StatusCode::UNAUTHORIZED).await?;
	let session = response["session"]
		.as_str()
		.expect("UIAA session");

	let stage = json!({"type": "m.login.registration_token", "token": TOKEN, "session": session});
	let body = json!({"username": "fresh", "password": SHORT, "auth": stage});

	refuses_short(services, &client, &url, &body).await?;

	let body = json!({
		"username": "fresh",
		"password": PASSWORD,
		"auth": {"type": "m.login.registration_token", "token": TOKEN, "session": session},
	});

	post_json(&client, &url, &body, StatusCode::OK).await?;
	registered(services).await?;

	// The spent token was the last one, so what the configuration says applies again.
	let body = json!({"username": "later", "password": PASSWORD});

	offers(&client, &url, &body, "m.login.dummy").await
}

/// Asserts that a short password is refused before anything is spent.
///
/// The refusal opens no session, and the token stays good for the next attempt.
#[tracing::instrument(level = "debug", skip_all)]
async fn refuses_short(services: &Services, client: &Client, url: &str, body: &Value) -> Result {
	let response = post_json(client, url, body, StatusCode::BAD_REQUEST).await?;
	let fresh = local(services, "fresh")?;

	assert_eq!(response["errcode"], "M_WEAK_PASSWORD", "{response}");
	assert!(response.get("session").is_none(), "{response}");
	assert!(!services.users.exists(&fresh).await);
	unspent(services).await;

	Ok(())
}

async fn native(services: &Services, base: &str) -> Result {
	prepare(services).await?;
	pending_request(services)?;

	let client = Client::builder()
		.redirect(Policy::none())
		.build()?;

	let url = format!("{base}/_tuwunel/oidc/native");
	let response = post_form(&client, &url, "ghost", StatusCode::BAD_REQUEST).await?;
	let text = response.text().await?;

	assert!(text.contains("User ID is not available."));
	unspent(services).await;

	let seen = UserId::parse("@seen:remote.example")?;

	services
		.users
		.create_if_absent(&seen, None, None)
		.await?;

	for name in ["@unseen:remote.example", seen.as_str()] {
		let response = post_form(&client, &url, name, StatusCode::BAD_REQUEST).await?;
		let text = response.text().await?;

		assert!(text.contains("Username names another server."), "{name}: {text}");
		unspent(services).await;
	}

	let barred = local(services, "barred")?;
	let response = post_form(&client, &url, barred.as_str(), StatusCode::FORBIDDEN).await?;
	let text = response.text().await?;

	assert!(text.contains("That username is not allowed."), "{barred}: {text}");
	unspent(services).await;

	let form = registration_form("fresh", SHORT);
	let response = send(client.post(&url).form(&form), StatusCode::BAD_REQUEST).await?;
	let text = response.text().await?;

	assert!(text.contains("must be at least 8 characters long"), "{text}");
	assert!(text.contains(r#"minlength="8" placeholder="At least 8 characters""#), "{text}");
	unspent(services).await;

	let pending = services
		.oauth
		.get_server()?
		.peek_auth_request(REQ_ID)
		.await?;

	assert!(!pending.local_auth_selected, "the refusal claimed the sign-in");

	post_form(&client, &url, "fresh", StatusCode::SEE_OTHER).await?;
	registered(services).await
}

const fn registration_form<'a>(
	username: &'a str,
	password: &'a str,
) -> [(&'static str, &'a str); 5] {
	[
		("oidc_req_id", REQ_ID),
		("mode", "register"),
		("username", username),
		("password", password),
		("registration_token", TOKEN),
	]
}

async fn prepare(services: &Services) -> Result {
	let first = local(services, "first")?;

	register(services, &first).await?;

	let ghost = local(services, "ghost")?;

	member(services, &services.globals.server_user, &ghost, MembershipState::Invite).await?;
	member(services, &ghost, &ghost, MembershipState::Join).await?;

	issue(services).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn issue(services: &Services) -> Result {
	let expires = TokenExpires { max_uses: Some(1), max_age: None };

	services
		.registration_tokens
		.create_token(Some(TOKEN), None, expires)
		.await?;

	Ok(())
}

/// Store the authorization request the native page's submissions claim.
///
/// The page refuses a submission whose request is unknown before it reaches
/// the registration checks under test.
fn pending_request(services: &Services) -> Result {
	let now = SystemTime::now();
	let expires_at = now
		.checked_add(AUTH_REQUEST_LIFETIME)
		.expect("request expiry");

	let request = AuthRequest {
		client_id: "registration-probe".to_owned(),
		redirect_uri: "https://localhost/callback".to_owned(),
		scope: "openid urn:matrix:client:api:*".to_owned(),
		state: None,
		nonce: None,
		code_challenge: None,
		code_challenge_method: None,
		idp_id: None,
		local_auth_selected: false,
		response_mode: None,
		created_at: now,
		expires_at,
	};

	services
		.oauth
		.get_server()?
		.store_auth_request(REQ_ID, &request);

	Ok(())
}

async fn post_json(
	client: &Client,
	url: &str,
	body: &Value,
	status: StatusCode,
) -> Result<Value> {
	let response = send(client.post(url).json(body), status).await?;

	response.json().await.map_err(Into::into)
}

async fn post_form(
	client: &Client,
	url: &str,
	username: &str,
	status: StatusCode,
) -> Result<Response> {
	let form = registration_form(username, PASSWORD);

	send(client.post(url).form(&form), status).await
}

async fn send(request: RequestBuilder, status: StatusCode) -> Result<Response> {
	let response = request
		.send()
		.await
		.map_err(ReqwestError::without_url)?;

	assert_eq!(response.status(), status);

	Ok(response)
}

async fn unspent(services: &Services) {
	services
		.registration_tokens
		.is_token_valid(TOKEN)
		.await
		.expect("refused name spent registration token");
}

async fn registered(services: &Services) -> Result {
	assert!(
		services
			.registration_tokens
			.is_token_valid(TOKEN)
			.await
			.is_err()
	);

	let fresh = local(services, "fresh")?;

	assert!(services.users.exists(&fresh).await);

	Ok(())
}

fn local(services: &Services, name: &str) -> Result<OwnedUserId> {
	UserId::parse_with_server_name(name, services.globals.server_name()).map_err(Into::into)
}
