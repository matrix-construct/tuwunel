#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

mod fixture;

#[expect(
	dead_code,
	reason = "Provider flags and the account checks serve the other SSO tests."
)]
mod sso;

use std::{collections::HashMap, net::TcpListener, pin::pin, time::Duration};

use axum::{
	Form, Json, Router,
	extract::State,
	http::HeaderMap,
	routing::{get, post},
};
use axum_server::from_tcp;
use futures::future::select;
use reqwest::{
	Client, Response, StatusCode, Url,
	header::{AUTHORIZATION, LOCATION},
	redirect::Policy,
};
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result, at,
	utils::{BoolExt, future::OptionFutureExt},
};
use tuwunel_service::Services;

use self::{
	fixture::boot,
	sso::{authorize, complete, location, parameter, provider},
};

type TokenForm = HashMap<String, String>;

#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

const IDP: &str = "trust-idp";
const SUB: &str = "trustee";
const CALLBACK: &str = "_tuwunel/sso/callback";
const LISTED: &str = "client.example";
const LISTED_SCHEME: &str = "element";

/// The server's own public base URL, which is also the OIDC issuer.
///
/// Nothing listens there: the callback reads it only to decide where a
/// sign-in may return directly.
const ORIGIN: &str = "https://matrix.example";

/// Whether this build serves the OIDC pages.
///
/// Without `oidc`, `well_known.client` beside a provider prevents startup, so
/// the option is set only where the pages exist. Elsewhere their addresses are
/// ordinary destinations, which get the confirmation page.
const OWN_PAGES: bool = cfg!(feature = "oidc");

/// A finished sign-in skips the confirmation page only for the server's own
/// sign-in pages and the redirect allowlist.
///
/// With `well_known.client` set, a sign-in bound for one of the three pages the
/// OIDC flows send through SSO, for a listed host over `https`, or for a listed
/// scheme returns there directly with its login token. Any other destination,
/// another address on the server's own origin or the listed non-loopback host
/// over `http` or another scheme included, gets the page asking the user to
/// continue.
#[test]
fn sso_redirect_trust() -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let issuer = format!("http://{}", listener.local_addr()?);
	let options: Vec<_> = provider(IDP, "trust", &issuer)
		.into_iter()
		.chain([
			"logging.enable=false".to_owned(),
			format!(
				"authentication.oidc.registration_allowed_redirect_hosts=[\"{LISTED}\", \
				 \"{LISTED_SCHEME}\"]"
			),
		])
		.chain(OWN_PAGES.then(|| format!("well_known.client=\"{ORIGIN}\"")))
		.collect();

	let options = options.iter().map(String::as_str);

	listener.set_nonblocking(true)?;

	boot("sso-redirect-trust", options, async move |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let serve = serve_provider(listener, issuer);
		let exercise = exercise(Site { services, base, client: &client });

		select(pin!(serve), pin!(exercise))
			.await
			.factor_first()
			.0
	})
}

/// Serve the identity provider endpoints until the test is done.
///
/// A callback's code is the subject, which the token endpoint returns as the
/// access token and userinfo reports back. Serving stops only on failure.
async fn serve_provider(listener: TcpListener, issuer: String) -> Result {
	let app = Router::new()
		.route("/.well-known/openid-configuration", get(discover))
		.route("/token", post(token))
		.route("/userinfo", get(userinfo))
		.with_state(issuer);

	from_tcp(listener)?
		.serve(app.into_make_service())
		.await?;

	Err!("the identity provider stand-in stopped serving")
}

async fn discover(State(issuer): State<String>) -> Json<Value> {
	Json(json!({ "issuer": issuer }))
}

async fn token(Form(form): Form<TokenForm>) -> Json<Value> {
	Json(json!({ "access_token": form["code"], "token_type": "Bearer" }))
}

async fn userinfo(headers: HeaderMap) -> Json<Value> {
	let sub = headers[AUTHORIZATION]
		.to_str()
		.expect("bearer token")
		.trim_start_matches("Bearer ");

	Json(json!({ "sub": sub, "preferred_username": sub }))
}

async fn exercise(site: Site<'_>) -> Result {
	let own_page = async |destination: &str| {
		OWN_PAGES
			.then_async(|| direct(site, destination))
			.unwrap_or_else_async(|| confirmed(site, destination))
			.await
	};

	own_page(&format!("{ORIGIN}/_tuwunel/oidc/_complete?oidc_req_id=request")).await?;
	own_page(&format!("{ORIGIN}/_tuwunel/oidc/account_callback?action=profile")).await?;
	own_page(&format!("{ORIGIN}/_tuwunel/oidc/device_callback?user_code=BCDF-GHJK")).await?;
	direct(site, &format!("https://{LISTED}/callback")).await?;
	confirmed(site, &format!("http://{LISTED}/callback")).await?;
	confirmed(site, &format!("{LISTED_SCHEME}x://{LISTED}/callback")).await?;
	direct(site, &format!("{LISTED_SCHEME}://connect")).await?;
	confirmed(site, &format!("{ORIGIN}/reports/authored.html")).await?;
	confirmed(site, "https://elsewhere.example/callback").await
}

/// A sign-in bound for `destination` returns there directly.
///
/// The response is a `302` to the destination with a login token appended,
/// and the token resolves to the provider's subject.
async fn direct(site: Site<'_>, destination: &str) -> Result {
	let response = sign_in(site, destination).await?;
	let redirect = location(&response)?;
	let token = parameter(&redirect, "loginToken");
	let expected = Url::parse_with_params(destination, [("loginToken", &token)])?;

	assert_eq!(response.status(), StatusCode::FOUND, "{destination}");
	assert_eq!(redirect, expected, "{destination}");

	let user_id = site
		.services
		.users
		.find_from_login_token(&token)
		.await?;

	assert_eq!(user_id.localpart(), SUB, "{destination}");

	Ok(())
}

/// A sign-in bound for `destination` stops at the confirmation page.
///
/// The response carries no `Location` header, and the page names the
/// destination the user would continue to, without its query.
async fn confirmed(site: Site<'_>, destination: &str) -> Result {
	let response = sign_in(site, destination).await?;
	let status = response.status();
	let redirect = response.headers().get(LOCATION).cloned();

	assert_eq!(redirect, None, "{destination} redirected without confirmation");
	assert_eq!(status, StatusCode::OK, "{destination}");

	let page = response.text().await?;
	let target = destination
		.split_once('?')
		.map_or(destination, at!(0));

	assert!(page.contains("Continue sign-in"), "{destination}: {page}");
	assert!(page.contains(target), "{destination}: {page}");

	Ok(())
}

async fn sign_in(site: Site<'_>, destination: &str) -> Result<Response> {
	let Site { base, client, .. } = site;
	let grant = authorize(client, base, IDP, destination).await?;
	let callback = format!("{base}/{CALLBACK}/{IDP}");

	complete(client, &callback, &grant, SUB).await
}
