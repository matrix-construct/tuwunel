#![cfg(test)]

#[expect(
	dead_code,
	reason = "Only listener readiness is shared with the client API harness."
)]
mod client;

mod fixture;

#[path = "fixture/plain_stub.rs"]
mod plain_stub;

#[expect(
	dead_code,
	reason = "This test's own token endpoint spoils the ID token it returns."
)]
mod sso;

use std::time::Duration;

use axum::{
	Form, Json, Router,
	extract::State,
	routing::{get, post},
};
use reqwest::{Client, Response, StatusCode, header::LOCATION, redirect::Policy};
use serde_json::{Value, json};
use tuwunel_core::Result;
use tuwunel_service::{
	Services,
	oauth::{fallback_localpart, unique_id_sub},
};

use self::{
	fixture::boot,
	plain_stub::{loopback, serve},
	sso::{
		CLIENT, authorize, complete, exists, flag,
		jwt::sign,
		provider, signed_in,
		stand_in::{TokenForm, discover, id_claims, userinfo},
	},
};

/// The server under test and the browser signing in to it.
#[derive(Clone, Copy)]
struct Site<'a> {
	services: &'a Services,
	base: &'a str,
	client: &'a Client,
}

const CHECKED: &str = "checked-idp";
const UNCHECKED: &str = "unchecked-idp";
const APPLE: &str = "apple-idp";
const TRUSTED_APPLE: &str = "trusted-apple-idp";
const MANUAL: &str = "manual-idp";
const CALLBACK: &str = "_tuwunel/sso/callback";

/// A provider's ID token has to answer the sign-in that asked for it.
///
/// A token naming this provider, this client, a future expiry and the sign-in's
/// own nonce signs in, as does a response with no ID token at all. One that is
/// no JWT, or misses on any of those four claims, is refused and leaves no
/// account, unless the provider has `check_id_token` turned off. The Apple
/// brand, whose identity comes from the token itself, is held to the same
/// checks, and a trusted one adopts no account by an email its token reports
/// unverified. A provider with discovery turned off signs in on its default
/// endpoints, with no discovery document to fetch. Its token may add a trailing
/// slash to the issuer, which a token from a provider with discovery has to
/// spell as the document does.
#[test]
fn sso_id_token() -> Result {
	let (listener, issuer) = loopback()?;
	let options: Vec<_> = [
		provider(CHECKED, "checked", &issuer),
		provider(UNCHECKED, "unchecked", &issuer),
		provider(APPLE, "appleoidc", &format!("{issuer}/apple")),
		provider(TRUSTED_APPLE, "appleoidc", &format!("{issuer}/apple")),
		provider(MANUAL, "manual", &format!("{issuer}/manual")),
	]
	.into_iter()
	.flatten()
	.chain([
		flag(UNCHECKED, "check_id_token", false),
		flag(MANUAL, "discovery", false),
		flag(TRUSTED_APPLE, "trusted", true),
		format!("identity_provider.{TRUSTED_APPLE}.userid_claims=[\"preferred_username\"]"),
		"logging.enable=false".to_owned(),
		"authentication.oidc.registration_allowed_redirect_hosts=[\"client.example\"]".to_owned(),
	])
	.collect();

	let options = options.iter().map(String::as_str);

	boot("sso-id-token", options, async move |services, base| {
		let client = Client::builder()
			.redirect(Policy::none())
			.timeout(Duration::from_secs(10))
			.build()?;

		let _stand_in = serve(services, listener, mounts(issuer))?;

		exercise(Site { services, base, client: &client }).await
	})
}

/// The provider's endpoints at its own root and on the two mounts.
///
/// A callback's code is `mode.sub.nonce`. The token endpoint returns `sub` as
/// the access token, which userinfo reports back, and an ID token for `sub`
/// answering that nonce, in the shape `mode` names. The Apple mount has no
/// userinfo endpoint and the manual mount no discovery document.
fn mounts(issuer: String) -> Router {
	let apple = Router::new()
		.route("/.well-known/openid-configuration", get(discover))
		.route("/token", post(token))
		.with_state(format!("{issuer}/apple"));

	let manual = Router::new()
		.route("/token", post(token))
		.route("/userinfo", get(userinfo))
		.with_state(format!("{issuer}/manual"));

	Router::new()
		.route("/.well-known/openid-configuration", get(discover))
		.route("/token", post(token))
		.route("/userinfo", get(userinfo))
		.with_state(issuer)
		.nest("/apple", apple)
		.nest("/manual", manual)
}

async fn token(State(issuer): State<String>, Form(form): Form<TokenForm>) -> Json<Value> {
	let (mode, identity) = form["code"]
		.split_once('.')
		.expect("mode and identity");

	let (sub, nonce) = identity
		.split_once('.')
		.expect("subject and nonce");

	let iss = match mode {
		| "slash" => format!("{issuer}/"),
		| _ => issuer,
	};

	let client_id = &form["client_id"];
	let claims = [("email", json!(format!("{sub}@example.org"))), ("azp", json!(client_id))]
		.into_iter()
		.fold(id_claims(&iss, client_id, sub, nonce), with_claim);

	let id_token = match mode {
		| "absent" => None,
		| "opaque" => Some(format!("id.{sub}")),
		| _ => sign("stand-in", &spoiled(claims, mode))
			.expect("signed ID token")
			.into(),
	};

	let response = [("access_token", json!(sub)), ("token_type", json!("Bearer"))]
		.into_iter()
		.chain(id_token.map(|id_token| ("id_token", json!(id_token))))
		.map(|(name, value)| (name.to_owned(), value))
		.collect();

	Json(Value::Object(response))
}

/// The claims with the one `mode` names replaced by a value no check accepts,
/// or unchanged when `mode` names no claim.
fn spoiled(claims: Value, mode: &str) -> Value {
	let wrong = match mode {
		| "iss" => json!("https://elsewhere.example"),
		| "aud" => json!("another-client"),
		| "exp" => json!(1),
		| "nonce" => json!("another-nonce"),
		| "email_verified" => json!(false),
		| _ => return claims,
	};

	with_claim(claims, (mode, wrong))
}

fn with_claim(mut claims: Value, (name, value): (&str, Value)) -> Value {
	claims[name] = value;
	claims
}

async fn exercise(site: Site<'_>) -> Result {
	accepted(site, CHECKED, "valid", "conforming").await?;
	accepted(site, CHECKED, "absent", "tokenless").await?;
	accepted(site, UNCHECKED, "opaque", "unchecked").await?;
	accepted(site, APPLE, "valid", "apple").await?;
	accepted(site, MANUAL, "valid", "manual").await?;
	accepted(site, MANUAL, "slash", "slashed").await?;
	refused(site, CHECKED, "opaque").await?;
	refused(site, CHECKED, "iss").await?;
	refused(site, CHECKED, "slash").await?;
	refused(site, CHECKED, "aud").await?;
	refused(site, CHECKED, "exp").await?;
	refused(site, CHECKED, "nonce").await?;
	refused(site, APPLE, "aud").await?;
	unvouched_names(site).await
}

/// A trusted Apple provider names a free account from an email its token
/// reports unverified, but adopts no existing account by it.
///
/// Its names are the email localpart, and `preferred_username` is the one claim
/// it may use. A token with no `email_verified` claim still adopts.
async fn unvouched_names(site: Site<'_>) -> Result {
	accepted(site, CHECKED, "valid", "aria").await?;
	accepted(site, CHECKED, "valid", "cleo").await?;
	accepted(site, TRUSTED_APPLE, "email_verified", "bram").await?;
	accepted(site, TRUSTED_APPLE, "valid", "cleo").await?;

	let response = sign_in(site, TRUSTED_APPLE, "email_verified", "aria").await?;
	let user_id = signed_in(site.services, &response).await?;
	let provider = site
		.services
		.oauth
		.providers
		.get(TRUSTED_APPLE)
		.await?;

	let identity = unique_id_sub((&provider, "aria"))?;

	assert_eq!(
		fallback_localpart(&identity),
		user_id.localpart(),
		"an unverified address adopts no existing account"
	);

	Ok(())
}

/// A sign-in the provider answers in `mode` lands in the account named `sub`.
async fn accepted(site: Site<'_>, idp: &str, mode: &str, sub: &str) -> Result {
	let response = sign_in(site, idp, mode, sub).await?;
	let user_id = signed_in(site.services, &response).await?;

	assert_eq!(user_id.localpart(), sub, "{idp} answering {mode}");

	Ok(())
}

/// Sign in at provider `idp` as `sub`, the provider answering in `mode`.
async fn sign_in(site: Site<'_>, idp: &str, mode: &str, sub: &str) -> Result<Response> {
	let Site { base, client, .. } = site;
	let grant = authorize(client, base, idp, CLIENT).await?;
	let callback = format!("{base}/{CALLBACK}/{idp}");
	let code = format!("{mode}.{sub}.{}", grant.nonce);

	complete(client, &callback, &grant, &code).await
}

/// A sign-in the provider answers in `mode` is refused, with no login token and
/// no account.
async fn refused(site: Site<'_>, idp: &str, mode: &str) -> Result {
	let sub = format!("{mode}-{idp}");
	let response = sign_in(site, idp, mode, &sub).await?;

	assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{idp} answering {mode}");
	assert!(!response.headers().contains_key(LOCATION), "{idp} answering {mode} redirected");
	assert!(!exists(site.services, &sub).await?, "{idp} answering {mode} left an account");

	Ok(())
}
