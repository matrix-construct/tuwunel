//! The provider's half of a sign-in, answering as the callback's code says.
//!
//! A code is `identity.nonce`: the identity to sign in as, then the grant's
//! nonce. The identity is `sub`, or `sub.username.mailbox` for a provider that
//! reports more, and is also the access token, so userinfo needs no state.

use std::collections::HashMap;

use axum::{
	Form, Json, Router,
	extract::State,
	http::HeaderMap,
	routing::{get, post},
};
use reqwest::header::AUTHORIZATION;
use serde_json::{Value, json};
use tuwunel_core::{at, utils::time::now_secs};

use super::jwt::sign;

pub(crate) type TokenForm = HashMap<String, String>;

/// The endpoints of a provider at `issuer`.
///
/// They sit at the paths the server derives for a provider whose discovery
/// document names none.
pub(crate) fn endpoints(issuer: String) -> Router {
	Router::new()
		.route("/.well-known/openid-configuration", get(discover))
		.route("/token", post(token))
		.route("/userinfo", get(userinfo))
		.with_state(issuer)
}

/// Answers discovery with the issuer alone.
///
/// The server then derives every endpoint, so a sign-in through a provider
/// serving this fails when a default path is wrong.
pub(crate) async fn discover(State(issuer): State<String>) -> Json<Value> {
	Json(json!({ "issuer": issuer }))
}

pub(crate) async fn token(
	State(issuer): State<String>,
	Form(form): Form<TokenForm>,
) -> Json<Value> {
	let (identity, nonce) = form["code"]
		.rsplit_once('.')
		.expect("identity and nonce");

	let sub = identity.split_once('.').map_or(identity, at!(0));

	let claims = id_claims(&issuer, &form["client_id"], sub, nonce);

	Json(json!({
		"access_token": identity,
		"refresh_token": format!("refresh.{identity}"),
		"id_token": sign("stand-in", &claims).expect("signed ID token"),
		"token_type": "Bearer",
	}))
}

/// The claims of an ID token the server accepts, for `sub` answering `nonce`.
///
/// A test wanting a refusal, or a further claim, changes them before signing.
pub(crate) fn id_claims(issuer: &str, client_id: &str, sub: &str, nonce: &str) -> Value {
	let now = now_secs();

	json!({
		"iss": issuer,
		"sub": sub,
		"aud": client_id,
		"exp": now.saturating_add(300),
		"iat": now,
		"nonce": nonce,
	})
}

/// Reports the claims the access token spells out.
///
/// A bare `sub` is its own `preferred_username` and has no address. Otherwise
/// the address is `mailbox` at the mixed-case domain `Example.ORG`, sent with
/// `email_verified` as the string `"true"`, or as false for a mailbox ending in
/// `.unverified`, or left out for one ending in `.unflagged`.
pub(crate) async fn userinfo(headers: HeaderMap) -> Json<Value> {
	let identity = bearer(&headers);
	let Some((sub, claims)) = identity.split_once('.') else {
		return Json(json!({ "sub": identity, "preferred_username": identity }));
	};

	let (username, mailbox) = claims
		.split_once('.')
		.expect("username and mailbox");

	let (mailbox, verified) = match mailbox.rsplit_once('.') {
		| Some((mailbox, "unflagged")) => (mailbox, None),
		| Some((mailbox, "unverified")) => (mailbox, Some(json!(false))),
		| _ => (mailbox, Some(json!("true"))),
	};

	let claims = [
		("sub", json!(sub)),
		("preferred_username", json!(username)),
		("email", json!(format!("{mailbox}@Example.ORG"))),
	]
	.into_iter()
	.chain(verified.map(|verified| ("email_verified", verified)))
	.map(|(claim, value)| (claim.to_owned(), value))
	.collect();

	Json(Value::Object(claims))
}

pub(crate) fn bearer(headers: &HeaderMap) -> &str {
	headers[AUTHORIZATION]
		.to_str()
		.expect("bearer token")
		.trim_start_matches("Bearer ")
}
