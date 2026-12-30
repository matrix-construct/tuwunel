//! What the OAuth pages and endpoints answer to a request they refuse.
//!
//! A page keeps the browser and offers a link back to an application it can
//! trust the address of. An endpoint answers its client in JSON.

#![cfg(test)]
#![cfg(feature = "oidc")]

use std::time::Duration;

use reqwest::{Client, Response, StatusCode, Url, header::LOCATION, redirect::Policy};
use serde_json::{Value, from_value, json};
use tuwunel_core::{Result, err, implement, ruma::OwnedUserId, utils::random_string};
use tuwunel_service::{Services, users::LoginTokenPurpose};

use self::{
	authorization::authorization, client::register_account, errors::errors, fixture::boot,
	links::links, polling::polling, provider_sign_up::provider_sign_up, scope::scope,
	sign_up::sign_up,
};

#[path = "oidc_refusals/authorization.rs"]
mod authorization;

#[expect(
	dead_code,
	reason = "Only registration is used from the client harness."
)]
mod client;

#[path = "fixture/config.rs"]
mod config;

#[path = "fixture/restore.rs"]
mod restore;

#[path = "oidc_refusals/errors.rs"]
mod errors;

mod fixture;

#[path = "oidc_refusals/links.rs"]
mod links;

#[path = "oidc_refusals/polling.rs"]
mod polling;

#[path = "oidc_refusals/provider_sign_up.rs"]
mod provider_sign_up;

#[path = "oidc_refusals/scope.rs"]
mod scope;

#[path = "oidc_refusals/sign_up.rs"]
mod sign_up;

struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: Client,
	user: OwnedUserId,
}

const API: &str = "urn:matrix:client:api:*";
const REDIRECT: &str = "https://app.example/callback?existing=a%26b";
const STATE: &str = "state&<quoted>\"'";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

const OPTIONS: [&str; 9] = [
	"logging.enable=false",
	"well_known.client=\"https://localhost\"",
	"registration.enable=true",
	"registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse=true",
	"authentication.oidc.native_auth=true",
	"authentication.oidc.require_client_approval=true",
	"authentication.oidc.rc_per_second=0",
	"smtp.connection_uri=\"smtp://127.0.0.1:1\"",
	"smtp.sender=\"Test <test@localhost>\"",
];

#[test]
fn oidc_refusals() -> Result { boot("oidc-refusals", OPTIONS, exercise) }

#[tracing::instrument(level = "debug", skip_all)]
async fn exercise(services: &Services, base: &str) -> Result {
	let user = register_account(services, "refused", "refused-password").await?;
	let client = Client::builder()
		.redirect(Policy::none())
		.timeout(Duration::from_secs(10))
		.build()?;

	let site = Site { services, base, client, user };

	authorization(&site).await?;
	errors(&site).await?;
	sign_up(&site).await?;
	provider_sign_up(&site).await?;
	links(&site).await?;
	polling(&site).await?;
	scope(&site).await
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn register_app(&self) -> Result<String> {
	self.register(json!({ "redirect_uris": [REDIRECT] }))
		.await
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn register(&self, metadata: Value) -> Result<String> {
	self.services
		.oauth
		.get_server()?
		.register_client(from_value(metadata)?)
		.await
		.map(|registration| registration.client_id)
}

/// Starts a sign-in and passes its login, up to the approval page.
///
/// Returns the request's ID and a login token for it.
#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn pending(&self, client_id: &str, mode: &str) -> Result<(String, String)> {
	let query = [&request(client_id)[..], &[("response_mode", mode)]].concat();
	let response = self.get("authorize", &query).await?;
	let native = response
		.headers()
		.get(LOCATION)
		.and_then(|location| location.to_str().ok())
		.ok_or_else(|| err!("the sign-in did not start: {}", response.status()))?;

	let req_id = parameter(&Url::parse(native)?, "oidc_req_id")
		.ok_or_else(|| err!("no request ID in {native}"))?;

	Ok((req_id, self.login_token(LoginTokenPurpose::Complete)))
}

#[implement(Site, params = "<'_>")]
fn login_token(&self, purpose: LoginTokenPurpose) -> String {
	let token = random_string(32);
	let _expires_in = self
		.services
		.users
		.create_login_token(&self.user, &token, purpose);

	token
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn get(&self, page: &str, query: &[(&str, &str)]) -> Result<Response> {
	self.client
		.get(self.page(page))
		.query(query)
		.send()
		.await
		.map_err(Into::into)
}

#[implement(Site, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn post(&self, page: &str, form: &[(&str, &str)]) -> Result<Response> {
	self.client
		.post(self.page(page))
		.form(form)
		.send()
		.await
		.map_err(Into::into)
}

#[implement(Site, params = "<'_>")]
fn page(&self, page: &str) -> String { format!("{}/_tuwunel/oidc/{page}", self.base) }

fn request(client_id: &str) -> [(&str, &str); 7] {
	[
		("client_id", client_id),
		("redirect_uri", REDIRECT),
		("response_type", "code"),
		("scope", API),
		("state", STATE),
		("code_challenge", CHALLENGE),
		("code_challenge_method", "S256"),
	]
}

/// The link back to the application on a page of ours.
///
/// The page must not go there by itself. One that has no safe address to link to
/// gives none.
#[tracing::instrument(level = "debug", skip_all)]
async fn return_link(name: &str, response: Response, status: StatusCode) -> Result<Option<Url>> {
	assert_eq!(response.status(), status, "{name}");
	assert!(!response.headers().contains_key(LOCATION), "{name}");

	let html = response.text().await?;

	assert!(html.contains("<h1"), "{name}: not a page: {html}");
	assert!(!html.contains("http-equiv=\"refresh\""), "{name}");

	html.split("class=\"auth-continue-link\" href=\"")
		.nth(1)
		.and_then(|rest| rest.split('"').next())
		.map(|href| Url::parse(&href.replace("&amp;", "&").replace("&#x27;", "'")))
		.transpose()
		.map_err(Into::into)
}

fn parameter(url: &Url, name: &str) -> Option<String> {
	url.query_pairs()
		.find(|(key, _)| key == name)
		.map(|(_, value)| value.into_owned())
}
