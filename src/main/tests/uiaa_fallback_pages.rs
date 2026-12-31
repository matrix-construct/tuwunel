//! A browser completes the stages that a client cannot display.
//!
//! Each page performs one stage of the client's request. The client then sends
//! the request again with only the session.

#![cfg(test)]
#![cfg(feature = "oidc")]

use std::iter::once;

use futures::{FutureExt, TryFutureExt};
use reqwest::{
	Client, Error as ReqwestError, RequestBuilder, Response, StatusCode,
	header::{CACHE_CONTROL, HeaderName, HeaderValue, LOCATION, REFERRER_POLICY, RETRY_AFTER},
	redirect::Policy,
};
use serde_json::{Value, json};
use tuwunel_core::{
	Config, Err, Result, implement,
	result::NotFound,
	ruma::{OwnedUserId, UserId},
};
use tuwunel_service::{
	Services,
	registration_tokens::{TokenExpires, TokenInfo},
	users::NewDevice,
};

use self::{
	bridge::Bridge, config::amend, fixture::boot, restore::restore,
	single_sign_on::single_sign_on_pages,
};

#[path = "appservice/bridge.rs"]
mod bridge;

#[expect(
	dead_code,
	reason = "Only listener readiness and the bridge's request are shared with the client API \
	          harness."
)]
mod client;
#[path = "fixture/config.rs"]
mod config;
mod fixture;
#[path = "fixture/restore.rs"]
mod restore;
#[path = "uiaa_fallback_pages/single_sign_on.rs"]
mod single_sign_on;

const TERMS: &str = "m.login.terms";
const TOKEN: &str = "m.login.registration_token";
const DUMMY: &str = "m.login.dummy";
const DONE: &str = r#"<script src="/_tuwunel/sso/complete.js"></script>"#;
const UNAVAILABLE: &str = "This step is not available. Go back to your app and try again.";
const NO_PAGE: &str = "This step has no page here. Go back to your app.";
const OPTIONS: [&str; 14] = [
	"logging.enable=false",
	"registration.yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse=true",
	"http.ip_source=\"x_real_ip\"",
	"well_known.client=\"https://localhost\"",
	"registration.enable=true",
	"registration_terms.privacy.version=\"1\"",
	"registration_terms.privacy.translations.en.name=\"Privacy <b>{error}</b>\"",
	"registration_terms.privacy.translations.en.url=\"https://example.test/privacy\"",
	"identity_provider.test-idp.client_id=\"test-idp\"",
	"identity_provider.test-idp.client_secret=\"test-secret\"",
	"identity_provider.test-idp.brand=\"test\"",
	"identity_provider.test-idp.issuer_url=\"https://idp.invalid\"",
	"identity_provider.test-idp.discovery=false",
	"authentication.oidc.native_auth=true",
];

const BRIDGE: Bridge<'_> = Bridge {
	id: "uiaa-fallback-pages",
	token: "uiaa-fallback-pages-bridge-token",
	sender_localpart: "pages-bridge",
	users: Some("@pagesbridged:localhost"),
	aliases: None,
};

struct Browser<'a> {
	services: &'a Services,
	client: Client,
	base: &'a str,
}

#[test]
#[tracing::instrument(level = "debug")]
fn uiaa_fallback_pages() -> Result {
	boot("uiaa-fallback-pages", OPTIONS, async |services, base| {
		let address =
			(HeaderName::from_static("x-real-ip"), HeaderValue::from_static("192.0.2.1"));

		let client = Client::builder()
			.redirect(Policy::none())
			.default_headers(once(address).collect())
			.build()?;

		let browser = Browser { services, client, base };

		browser.dummy_registers().await?;
		browser.token_and_terms_register().await?;
		browser.a_bridge_accepts_no_terms().await?;
		browser.guesses_are_limited().await?;
		browser.stages_without_a_page().await?;
		browser.sessions_of_users().await?;
		single_sign_on_pages(&browser).await
	})
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn dummy_registers(&self) -> Result {
	let offered = self.open("pagesoffered").await?;
	let original = amend(self.services, |mut config: Config| {
		config.registration_terms.clear();
		config
	})?;

	// Terms the operator removes meanwhile can no longer be accepted.
	self.refuses(TERMS, &offered, UNAVAILABLE).await?;
	assert_eq!(self.completed(&offered).await?, Value::Null);

	// Older clients ask for the page under r0.
	let session = self.open("pagesdummy").await?;
	let page = self.get("r0", DUMMY, &session).await?;

	assert_page(page, StatusCode::OK, r#"<form class="auth-form" method="POST">"#).await?;

	let done = self.post("r0", DUMMY, &session, &[]).await?;

	assert_done(done).await?;
	assert_eq!(self.register("pagesdummy", &session).await?.0, StatusCode::OK);

	let accepted = self
		.accepted_terms(&self.user("pagesdummy")?)
		.await?;

	assert_eq!(accepted, None, "no terms were asked for");

	restore(self.services, &original)
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn accepted_terms(&self, user_id: &UserId) -> Result<Option<Value>> {
	self.services
		.account_data
		.get_global(user_id, "m.accepted_terms".into())
		.map_ok(|event: Value| event["content"]["accepted"].clone())
		.map(NotFound::optional)
		.await
}

/// Registration asks for the token before the terms, each on its own page.
///
/// The page finishes no request: the client does, with only the session.
#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn token_and_terms_register(&self) -> Result {
	let expires = TokenExpires { max_uses: Some(8), max_age: None };
	let (token, _) = self
		.services
		.registration_tokens
		.create_token(None, None, expires)
		.await?;

	let session = self.open("pagesboth").await?;
	let early = self.get("v3", TERMS, &session).await?;

	assert_page(early, StatusCode::NOT_FOUND, UNAVAILABLE).await?;

	let early = self
		.post("v3", TERMS, &session, &[("accept_terms", "on")])
		.await?;

	assert_page(early, StatusCode::NOT_FOUND, UNAVAILABLE).await?;

	let page = self.get("v3", TOKEN, &session).await?;

	let headers = page.headers();

	assert_eq!(headers[CACHE_CONTROL], "no-store");
	assert_eq!(headers[REFERRER_POLICY], "no-referrer");
	assert_page(page, StatusCode::OK, r#"name="registration_token""#).await?;

	let wrong = self
		.post("v3", TOKEN, &session, &[("registration_token", "wrong")])
		.await?;

	assert_page(wrong, StatusCode::FORBIDDEN, r#"<p class="err">Invalid registration token."#)
		.await?;

	assert_eq!(self.completed(&session).await?, Value::Null);

	// The second press finds the stage done.
	for _ in 0..2 {
		let fields = [("registration_token", token.as_str())];
		let done = self.post("v3", TOKEN, &session, &fields).await?;

		assert_done(done).await?;
		assert_eq!(self.uses(&token).await?, 1);
	}

	assert_done(self.get("v3", TOKEN, &session).await?).await?;

	let page = self
		.get("v3", TERMS, &session)
		.await?
		.error_for_status()?
		.text()
		.await?;

	assert!(page.contains(r#"href="https://example.test/privacy""#), "{page}");
	assert!(!page.contains("<b>") && !page.contains("pagesboth"), "{page}");
	assert!(page.contains("Privacy &lt;b&gt;"), "{page}");

	let unticked = self.post("v3", TERMS, &session, &[]).await?;

	assert_page(unticked, StatusCode::FORBIDDEN, "You must accept the terms").await?;
	assert_eq!(self.completed(&session).await?, json!([TOKEN]));

	let accepted = self
		.post("v3", TERMS, &session, &[("accept_terms", "on")])
		.await?;

	assert_done(accepted).await?;

	let user_id = self.user("pagesboth")?;

	assert!(!self.services.users.exists(&user_id).await, "a page creates no account");
	assert_eq!(self.register("pagesboth", &session).await?.0, StatusCode::OK);
	assert!(self.services.users.exists(&user_id).await);
	let accepted = Some(json!(["https://example.test/privacy"]));

	assert_eq!(self.accepted_terms(&user_id).await?, accepted);
	assert_eq!(self.uses(&token).await?, 1);

	let spent = self.get("v3", TERMS, &session).await?;

	assert_page(spent, StatusCode::NOT_FOUND, UNAVAILABLE).await
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn a_bridge_accepts_no_terms(&self) -> Result {
	let exclusive = true;

	self.services
		.appservice
		.register_appservice(BRIDGE.registration(exclusive))
		.await?;

	let body = json!({
		"type": "m.login.application_service",
		"username": "pagesbridged",
		"inhibit_login": true,
	});

	let bridge = client::Client {
		services: self.services,
		base: self.base,
		token: BRIDGE.token,
	};

	bridge.post("register", &body).await?;

	let user_id = self.user("pagesbridged")?;

	assert!(self.services.users.exists(&user_id).await);
	assert_eq!(self.accepted_terms(&user_id).await?, None);

	Ok(())
}

/// Token guesses share the rate limit of the token validity endpoint.
///
/// Another client's address keeps its own allowance.
#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn guesses_are_limited(&self) -> Result {
	let session = self.open("pagesguess").await?;
	let guess = async |client: &str| {
		self.client
			.post(self.address("v3", TOKEN, &session))
			.header("x-real-ip", client)
			.form(&[("registration_token", "guess")])
			.send()
			.await
			.map_err(ReqwestError::without_url)
	};

	for _ in 0..5 {
		assert_eq!(guess("192.0.2.7").await?.status(), StatusCode::FORBIDDEN);
	}

	let limited = guess("192.0.2.7").await?;

	assert!(limited.headers().contains_key(RETRY_AFTER));
	assert_page(limited, StatusCode::TOO_MANY_REQUESTS, r#"name="registration_token""#).await?;
	assert_eq!(guess("192.0.2.8").await?.status(), StatusCode::FORBIDDEN);

	Ok(())
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn stages_without_a_page(&self) -> Result {
	let session = self.open("pagesnone").await?;

	for stage in [
		"m.login.password",
		"m.login.email.identity",
		"m.login.recaptcha",
		"org.example.stage",
	] {
		self.refuses(stage, &session, NO_PAGE).await?;
	}

	for stage in [TOKEN, TERMS, DUMMY] {
		let page = self.get("v3", stage, "no-such-session").await?;

		assert_page(page, StatusCode::NOT_FOUND, UNAVAILABLE).await?;
	}

	let page = self.get("v3", DUMMY, &session).await?;

	assert_page(page, StatusCode::NOT_FOUND, UNAVAILABLE).await
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn refuses(&self, stage: &str, session: &str, message: &str) -> Result {
	let fields = [("accept_terms", "on"), ("registration_token", "guess")];
	let page = self.get("v3", stage, session).await?;

	assert_page(page, StatusCode::NOT_FOUND, message).await?;

	let page = self.post("v3", stage, session, &fields).await?;

	assert_page(page, StatusCode::NOT_FOUND, message).await
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn sessions_of_users(&self) -> Result {
	let session = self.deactivation("pagesuser").await?;

	for stage in [TOKEN, TERMS, DUMMY] {
		self.refuses(stage, &session, UNAVAILABLE).await?;
	}

	let Some((.., info)) = self
		.services
		.uiaa
		.get_uiaa_session_by_session_id(&session)
		.await
	else {
		return Err!("the user's session is gone");
	};

	assert_eq!(info.completed, []);

	Ok(())
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn deactivation(&self, localpart: &str) -> Result<String> {
	let user_id = self.user(localpart)?;
	let token = format!("uiaa-fallback-pages-access-token-{localpart}");
	let new_device = NewDevice {
		access_token: Some(&token),
		..Default::default()
	};

	self.services
		.users
		.create(&user_id, Some("a-password"), None)
		.await?;

	self.services
		.users
		.create_device(&user_id, new_device)
		.await?;

	let challenge: Value = self
		.client
		.post(format!("{}/_matrix/client/v3/account/deactivate", self.base))
		.bearer_auth(&token)
		.json(&json!({}))
		.send()
		.await?
		.json()
		.await?;

	Ok(session_of(&challenge))
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn open(&self, username: &str) -> Result<String> {
	let body = json!({"username": username, "password": "a-password"});
	let (status, challenge) = self.post_registration(&body).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");

	Ok(session_of(&challenge))
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn register(&self, username: &str, session: &str) -> Result<(StatusCode, Value)> {
	let body = json!({
		"username": username,
		"password": "a-password",
		"auth": {"session": session},
	});

	self.post_registration(&body).await
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn completed(&self, session: &str) -> Result<Value> {
	let (status, answer) = self.register("pagesasked", session).await?;

	assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");

	Ok(answer["completed"].clone())
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn post_registration(&self, body: &Value) -> Result<(StatusCode, Value)> {
	let response = self
		.client
		.post(format!("{}/_matrix/client/v3/register", self.base))
		.json(body)
		.send()
		.await?;

	let status = response.status();
	let body = response.json().await?;

	Ok((status, body))
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn get(&self, version: &str, stage: &str, session: &str) -> Result<Response> {
	answered(
		self.client
			.get(self.address(version, stage, session)),
	)
	.await
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn post(
	&self,
	version: &str,
	stage: &str,
	session: &str,
	fields: &[(&str, &str)],
) -> Result<Response> {
	let address = self.address(version, stage, session);

	answered(self.client.post(address).form(fields)).await
}

#[implement(Browser, params = "<'_>")]
fn address(&self, version: &str, stage: &str, session: &str) -> String {
	let base = self.base;

	format!("{base}/_matrix/client/{version}/auth/{stage}/fallback/web?session={session}")
}

#[implement(Browser, params = "<'_>")]
fn user(&self, localpart: &str) -> Result<OwnedUserId> {
	UserId::parse_with_server_name(localpart, self.services.globals.server_name())
		.map_err(Into::into)
}

#[implement(Browser, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn uses(&self, token: &str) -> Result<u64> {
	match self
		.services
		.registration_tokens
		.get_token_info(token)
		.await?
	{
		| TokenInfo::Database(info) => Ok(info.uses),
		| TokenInfo::Config => Err!("the token is not a configured one"),
	}
}

/// The address holds the session, so an error does not name it.
#[tracing::instrument(level = "debug", skip_all)]
async fn answered(request: RequestBuilder) -> Result<Response> {
	request
		.send()
		.await
		.map_err(|error| error.without_url().into())
}

async fn assert_done(response: Response) -> Result {
	assert_page(response, StatusCode::OK, DONE).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn assert_page(response: Response, status: StatusCode, text: &str) -> Result {
	assert!(!response.headers().contains_key(LOCATION), "{response:?}");
	assert_eq!(response.status(), status, "{response:?}");

	let page = response.text().await?;

	assert!(page.contains(text), "{page}");

	Ok(())
}

fn session_of(challenge: &Value) -> String {
	challenge["session"]
		.as_str()
		.expect("an authentication session")
		.to_owned()
}
