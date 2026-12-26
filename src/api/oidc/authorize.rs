use std::{net::IpAddr, time::SystemTime};

use axum::{
	extract::State,
	response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Result, err,
	utils::{BoolExt, random_string, url::is_loopback},
};
use tuwunel_service::{
	Services,
	oauth::server::{AUTH_REQUEST_LIFETIME, AuthRequest},
};
use url::Url;

use super::{
	OIDC_REQ_ID_LENGTH,
	account::account_error_response,
	authorization_sso_url,
	refusal::{ClientReturn, Refusal},
	requested_scope,
};
use crate::ClientIp;

#[derive(Debug, Deserialize)]
pub(crate) struct AuthorizeParams {
	client_id: String,
	redirect_uri: String,
	response_type: Option<String>,
	response_mode: Option<String>,
	scope: Option<String>,
	state: Option<String>,
	nonce: Option<String>,
	code_challenge: Option<String>,
	code_challenge_method: Option<String>,
	#[serde(default)]
	idp_id: Option<String>,
	#[serde(default)]
	prompt: Option<String>,
}

impl<'a> From<&'a AuthorizeParams> for ClientReturn<'a> {
	fn from(params: &'a AuthorizeParams) -> Self {
		Self {
			redirect_uri: &params.redirect_uri,
			response_mode: params.response_mode.as_deref(),
			state: params.state.as_deref(),
		}
	}
}

/// Starts a sign-in, or shows the browser why it cannot.
///
/// A fault found once the client and its address are known to be good also
/// offers a link that takes the error back to the client. Nothing is sent there
/// by itself: anyone may register a client, so its address is not trusted.
pub(crate) async fn authorize_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	request: axum::extract::Request,
) -> Response {
	let query = request.uri().query().unwrap_or_default();

	authorize(&services, client, query)
		.await
		.unwrap_or_else(|e| account_error_response(&e))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn authorize(services: &Services, client: IpAddr, query: &str) -> Result<Response> {
	let oidc = services.oauth.get_server()?;

	services.oauth.check_rate_limit(client)?;

	let params: AuthorizeParams = serde_html_form::from_str(query)?;

	validate_redirect_uri(services, &params).await?;

	let idp_id = match check_request(services, &params) {
		| Ok(idp_id) => idp_id,
		| Err(refusal) => return Ok(refusal.page(ClientReturn::from(&params))),
	};

	let create = params.prompt.as_deref() == Some("create");
	let request = pending_request(params, idp_id);
	let req_id = random_string(OIDC_REQ_ID_LENGTH);

	let response = sign_in_url(services, &request, &req_id, create)
		.map(|url| {
			oidc.store_auth_request(&req_id, &request);

			Redirect::temporary(url.as_str()).into_response()
		})
		.map_err(Refusal::from)
		.unwrap_or_else(|refusal| refusal.page(ClientReturn::from(&request)));

	Ok(response)
}

#[tracing::instrument(level = "debug", skip_all)]
async fn validate_redirect_uri(services: &Services, params: &AuthorizeParams) -> Result {
	services
		.oauth
		.get_server()
		.expect("OIDC already configured")
		.get_client(&params.client_id)
		.await?
		.redirect_uris
		.iter()
		.any(|uri| redirect_uri_matches(uri, &params.redirect_uri))
		.into_option()
		.ok_or_else(|| err!(Request(InvalidParam("redirect_uri not registered for this client"))))
}

/// Checks everything but the client and its address, and names the provider that
/// signs the user in.
///
/// No provider is named where the built-in page offers local accounts alongside
/// every provider.
fn check_request(
	services: &Services,
	params: &AuthorizeParams,
) -> Result<Option<String>, Refusal> {
	check_response_type(params.response_type.as_deref())?;
	check_response_mode(params.response_mode.as_deref())?;
	check_challenge(services, params)?;

	let scope = params.scope.as_deref().unwrap_or_default();

	requested_scope(services, scope).map_err(|error| Refusal { code: "invalid_scope", error })?;

	let providers = &services.oauth.providers;
	let idp_id = match params.idp_id.as_deref() {
		| None if services.config.authentication.oidc.native_auth => None,

		| Some(requested) => providers
			.find_config(requested)
			.map(|provider| Some(provider.id().to_owned()))
			.map_err(|_| err!(Request(InvalidParam("Unrecognized identity provider"))))?,

		| None => providers
			.get_default_id()
			.ok_or_else(|| err!(Config("identity_provider", "No identity provider configured")))
			.map(Some)?,
	};

	Ok(idp_id)
}

fn check_response_type(response_type: Option<&str>) -> Result<(), Refusal> {
	let (code, error) = match response_type {
		| Some("code") => return Ok(()),
		| None => ("invalid_request", err!(Request(InvalidParam("response_type is required")))),

		| Some(_) => (
			"unsupported_response_type",
			err!(Request(InvalidParam("Only response_type=code is supported"))),
		),
	};

	Err(Refusal { code, error })
}

fn check_response_mode(response_mode: Option<&str>) -> Result {
	if !matches!(response_mode, None | Some("query" | "fragment")) {
		return Err!(Request(InvalidParam(
			"Only response_mode=query or response_mode=fragment is supported"
		)));
	}

	Ok(())
}

// RFC 7636 / MSC2964: a challenge must use S256; bare `plain` is rejected.
fn check_challenge(services: &Services, params: &AuthorizeParams) -> Result {
	match (&params.code_challenge, params.code_challenge_method.as_deref()) {
		| (None, _) if services.config.authentication.oidc.require_pkce =>
			Err!(Request(InvalidParam("code_challenge is required (PKCE with S256)"))),

		| (Some(_), method) if method != Some("S256") =>
			Err!(Request(InvalidParam("Only code_challenge_method=S256 is supported"))),

		| _ => Ok(()),
	}
}

fn pending_request(params: AuthorizeParams, idp_id: Option<String>) -> AuthRequest {
	let now = SystemTime::now();
	let expires_at = now
		.checked_add(AUTH_REQUEST_LIFETIME)
		.unwrap_or(now);

	AuthRequest {
		client_id: params.client_id,
		redirect_uri: params.redirect_uri,
		scope: params.scope.unwrap_or_default(),
		state: params.state,
		nonce: params.nonce,
		code_challenge: params.code_challenge,
		code_challenge_method: params.code_challenge_method,
		// The IdP that authenticated the user, tagged on the device at token
		// exchange; absent in native mode (the account is local).
		idp_id,
		local_auth_selected: false,
		response_mode: params.response_mode,
		created_at: now,
		expires_at,
	}
}

fn sign_in_url(
	services: &Services,
	request: &AuthRequest,
	req_id: &str,
	create: bool,
) -> Result<Url> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/');

	if let Some(idp_id) = request.idp_id.as_deref() {
		return authorization_sso_url(base, idp_id, req_id, create);
	}

	let view = if create { "register" } else { "login" };
	let params = [("oidc_req_id", req_id), ("view", view)];

	Url::parse_with_params(&format!("{base}/_tuwunel/oidc/native"), params)
		.map_err(|_| err!(error!("Failed to build native auth URL")))
}

fn redirect_uri_matches(registered: &str, requested: &str) -> bool {
	match (Url::parse(registered), Url::parse(requested)) {
		| (..) if registered == requested => true,
		// MSC2966, RFC 8252 §7.3 and §8.3: a loopback redirect may use any port.
		| (Ok(reg), Ok(req)) if is_loopback_redirect(&reg) && is_loopback_redirect(&req) =>
			reg.scheme() == req.scheme()
				&& reg.username() == req.username()
				&& reg.password() == req.password()
				&& reg.host_str() == req.host_str()
				&& reg.path() == req.path()
				&& reg.query() == req.query()
				&& reg.fragment() == req.fragment(),

		| _ => false,
	}
}

fn is_loopback_redirect(uri: &Url) -> bool { uri.scheme() == "http" && is_loopback(uri) }

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn redirect_match_accepted() {
		for (registered, requested) in [
			("http://localhost/login", "http://localhost:3001/login"),
			("http://127.0.0.1/cb", "http://127.0.0.1:8080/cb"),
			("http://[::1]/cb", "http://[::1]:3001/cb"),
			("https://example.com/cb", "https://example.com/cb"),
		] {
			assert!(redirect_uri_matches(registered, requested), "{registered} {requested}");
		}
	}

	#[test]
	fn redirect_mismatch_rejected() {
		for (registered, requested) in [
			("http://localhost/login", "http://localhost:3001/other"),
			("http://localhost/login", "http://127.0.0.1:3001/login"),
			("http://localhost/login", "http://localhost:3001/login?x=1"),
			("http://localhost/login", "http://user@localhost:3001/login"),
			("http://example.com/cb", "http://example.com:3001/cb"),
			("https://localhost/login", "https://localhost:3001/login"),
			("https://example.com/cb", "https://example.com:8443/cb"),
		] {
			assert!(!redirect_uri_matches(registered, requested), "{registered} {requested}");
		}
	}
}
