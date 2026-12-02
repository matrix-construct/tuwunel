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
use futures::{TryStreamExt, future::select};
use reqwest::{
	Client, Response, StatusCode, Url,
	header::{AUTHORIZATION, LOCATION},
	redirect::Policy,
};
use serde_json::{Value, json};
use tuwunel_core::{
	Err, Result, at,
	utils::{BoolExt, IterStream, future::OptionFutureExt},
};
use tuwunel_service::{Services, users::LoginTokenPurpose};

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
const SCHEME_ONLY: &str = "com.example.client";
const APPROVED: &str = "approved.example";

const PURPOSES: [LoginTokenPurpose; 4] = [
	LoginTokenPurpose::Login,
	LoginTokenPurpose::Complete,
	LoginTokenPurpose::Account,
	LoginTokenPurpose::Device,
];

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
/// sign-in pages, the redirect allowlist and the approved redirect hosts.
///
/// With `well_known.client` set, a sign-in bound for one of the three pages the
/// OIDC flows send through SSO, for a host listed in either list over `https`,
/// or for a listed scheme returns there directly with its login token. Any other destination,
/// another address on the server's own origin or the listed non-loopback host
/// over `http` or another scheme included, gets the page asking the user to
/// continue. A scheme listed with a trailing colon names no host, so the
/// `https` host of that spelling gets the page too. A token bound for one of
/// the pages works at that page alone, and one bound for a client only at
/// `/login`.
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
				 \"{LISTED_SCHEME}\", \"{SCHEME_ONLY}:\"]"
			),
			format!("authentication.oidc.approved_redirect_hosts=[\"{APPROVED}\"]"),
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
	let own_page = async |page: &str, purpose| {
		let destination = format!("{ORIGIN}/_tuwunel/oidc/{page}");

		OWN_PAGES
			.then_async(|| direct(site, &destination, purpose))
			.unwrap_or_else_async(|| confirmed(site, &destination))
			.await
	};

	own_page("_complete?oidc_req_id=request", LoginTokenPurpose::Complete).await?;
	own_page("account_callback?action=profile", LoginTokenPurpose::Account).await?;
	own_page("device_callback?user_code=BCDF-GHJK", LoginTokenPurpose::Device).await?;
	direct(site, &format!("https://{LISTED}/callback"), LoginTokenPurpose::Login).await?;
	confirmed(site, &format!("http://{LISTED}/callback")).await?;
	confirmed(site, &format!("{LISTED_SCHEME}x://{LISTED}/callback")).await?;
	direct(site, &format!("{LISTED_SCHEME}://connect"), LoginTokenPurpose::Login).await?;
	direct(site, &format!("{SCHEME_ONLY}:/callback"), LoginTokenPurpose::Login).await?;
	confirmed(site, &format!("https://{SCHEME_ONLY}/callback")).await?;
	direct(site, &format!("https://{APPROVED}/callback"), LoginTokenPurpose::Login).await?;
	confirmed(site, &format!("http://{APPROVED}/callback")).await?;
	confirmed(site, &format!("{ORIGIN}/reports/authored.html")).await?;
	confirmed(site, "https://elsewhere.example/callback").await
}

/// A sign-in bound for `destination` returns there directly.
///
/// The response is a `302` to the destination with a login token appended.
/// Every other receiver this build serves refuses the token and leaves it
/// unspent; redeemed through the users service for `purpose`, it then
/// resolves to the provider's subject.
async fn direct(site: Site<'_>, destination: &str, purpose: LoginTokenPurpose) -> Result {
	let response = sign_in(site, destination).await?;
	let redirect = location(&response)?;
	let token = parameter(&redirect, "loginToken");
	let expected = Url::parse_with_params(destination, [("loginToken", &token)])?;

	assert_eq!(response.status(), StatusCode::FOUND, "{destination}");
	assert_eq!(redirect, expected, "{destination}");

	PURPOSES
		.into_iter()
		.filter(|receiver| receiver.ne(&purpose))
		.filter(|receiver| OWN_PAGES || receiver.eq(&LoginTokenPurpose::Login))
		.try_stream()
		.try_for_each(async |receiver| {
			let status = present(site, &token, receiver).await?;
			let refusal = match receiver {
				| LoginTokenPurpose::Complete => StatusCode::OK,
				| _ => StatusCode::FORBIDDEN,
			};

			assert_eq!(status, refusal, "{destination}: presented at {receiver:?}");

			Ok(())
		})
		.await?;

	let user_id = site
		.services
		.users
		.find_from_login_token(&token, purpose)
		.await?;

	assert_eq!(user_id.localpart(), SUB, "{destination}");

	Ok(())
}

/// Presents `token` where `receiver` names and returns the response status.
///
/// `/login`, the account page and the consent page refuse a token issued for
/// another page with `403`. A refusal at the completion page answers `200`
/// whether or not it could spend the token, so only the token surviving shows
/// that it was refused.
async fn present(site: Site<'_>, token: &str, receiver: LoginTokenPurpose) -> Result<StatusCode> {
	let Site { base, client, .. } = site;
	let page = |path: &str| format!("{base}/_tuwunel/oidc/{path}");
	let request = match receiver {
		| LoginTokenPurpose::Login => client
			.post(format!("{base}/_matrix/client/v3/login"))
			.json(&json!({ "type": "m.login.token", "token": token })),
		| LoginTokenPurpose::Account => client
			.get(page("account_callback"))
			.query(&[("action", "org.matrix.profile"), ("loginToken", token)]),
		| LoginTokenPurpose::Device => client
			.get(page("device_callback"))
			.query(&[("user_code", "BCDF-GHJK"), ("loginToken", token)]),
		| LoginTokenPurpose::Complete => client.post(page("_complete")).form(&[
			("oidc_req_id", "stale"),
			("loginToken", token),
			("action", "deny"),
		]),
	};

	Ok(request.send().await?.status())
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
