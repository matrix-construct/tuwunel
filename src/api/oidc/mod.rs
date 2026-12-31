// Headroom outside CI's Cargo builds, which keep rustc's default as the alarm.
#![cfg_attr(not(tuwunel_strict_depth), recursion_limit = "256")]

pub(crate) mod account;
pub(crate) mod auth_issuer;
pub(crate) mod auth_metadata;
pub(crate) mod authorize;
mod browser_session;
pub(crate) mod complete;
pub(crate) mod device;
pub(crate) mod jwks;
pub(crate) mod native;
mod refusal;
pub(crate) mod registration;
pub(crate) mod revoke;
pub(crate) mod token;
pub(crate) mod userinfo;

/// Provides the OpenID Connect route builder.
///
/// It groups discovery, authorization and callback endpoints.
pub mod routes;

use std::iter::once;

use axum::{
	Json,
	body::Body,
	extract::{Form, rejection::FormRejection},
	response::IntoResponse,
};
use http::{Response, StatusCode};
use log as _;
use ruma::{OwnedUserId, UserId};
use serde::Serialize;
use tuwunel_api::router::{ClientIp, RateLimitIp, State, UserAgent};
pub(crate) use tuwunel_core::utils::url::url_encode;
use tuwunel_core::{
	Err, Error, Result, err,
	itertools::Itertools,
	mod_ctor, mod_dtor,
	utils::{
		html::{escape as html_escape, escape_template_value},
		random_string,
	},
};
use tuwunel_service::{
	Services,
	oauth::server::{ClientRegistration, ReturnPage, narrow_scope},
	users::LoginToken,
};
use url::Url;

pub(crate) use self::{
	account::{
		ACCOUNT_MANAGEMENT_ACTIONS_SUPPORTED, account_css_route, account_js_route,
		get_account_callback_route, get_account_route, post_account_callback_route,
	},
	auth_issuer::auth_issuer_route,
	auth_metadata::openid_configuration_route,
	authorize::authorize_route,
	complete::{complete_route, post_complete_route},
	device::{
		device_authorization_route, get_device_callback_route, get_device_route,
		post_device_callback_route,
	},
	jwks::jwks_route,
	native::{native_get_route, native_submit_route},
	registration::{parse_https, registration_route},
	revoke::revoke_route,
	token::token_route,
	userinfo::userinfo_route,
};

const OIDC_REQ_ID_LENGTH: usize = 32;

const LOGIN_TOKEN_LENGTH: usize = 32;

#[derive(Serialize)]
struct OauthError<'a> {
	error: &'a str,
	error_description: &'a str,
}

/// Takes the form an OAuth endpoint was sent, or answers as RFC 6749 §5.2 asks.
///
/// Only a body that could not be read keeps its own status, such as one over the
/// size limit.
fn oauth_form<T>(form: Result<Form<T>, FormRejection>) -> Result<T, Response<Body>> {
	form.map(|Form(body)| body).map_err(|rejection| {
		let status = match &rejection {
			| FormRejection::BytesRejection(unread) => unread.status(),
			| _ => StatusCode::BAD_REQUEST,
		};

		oauth_error(status, "invalid_request", &rejection.body_text())
	})
}

/// Narrows a requested scope to what this server grants, returning any device
/// ID apart.
///
/// Each step of a sign-in judges the scope here under the settings of that
/// moment, so a client learns of a refusal at the first of them.
fn requested_scope(services: &Services, scope: &str) -> Result<(String, Option<String>)> {
	let config = &services.config.authentication.oidc;
	let (granted, device_id) = narrow_scope(scope, config.strict_scope)?;

	if device_id.is_none() && config.require_device_scope {
		return Err!(Request(InvalidParam(
			"a device scope (urn:matrix:client:device:<id>) is required"
		)));
	}

	Ok((granted, device_id))
}

fn invalid_scope(error: &Error) -> Response<Body> {
	oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &error.sanitized_message())
}

/// Asks a client past a rate limit to slow down.
///
/// An OAuth error has no field for the wait, so only `Retry-After` names it.
fn oauth_limited(limited: &Error, description: &str) -> Response<Body> {
	let refusal = oauth_error(StatusCode::TOO_MANY_REQUESTS, "slow_down", description);

	(limited.retry_after_header(), refusal).into_response()
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response<Body> {
	let body = OauthError { error, error_description: description };

	(status, Json(body)).into_response()
}

#[tracing::instrument(level = "debug", skip_all)]
async fn require_account_usable(services: &Services, user_id: &UserId) -> Result {
	services.users.deactivated_check(user_id).await?;
	services.users.locked_check(user_id).await
}

/// Builds the address of one of our own pages, carrying a fresh login token
/// for it.
///
/// The token is single-use and accepted by that page alone, so the address and
/// the token cannot disagree. It carries no provider, as for a user
/// authenticated by password.
fn login_token_url(
	services: &Services,
	user_id: &UserId,
	page: ReturnPage,
	params: &[(&str, &str)],
) -> Result<Url> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let token = random_string(LOGIN_TOKEN_LENGTH);
	let _expires_in = services
		.users
		.create_login_token(user_id, &token, page.into());

	let params = params
		.iter()
		.copied()
		.chain(once(("loginToken", token.as_str())));

	page.url(&issuer, params)
		.map_err(|_| err!(error!("Failed to build completion URL")))
}

async fn consume_login_token(
	services: &Services,
	token: Option<&str>,
	page: ReturnPage,
) -> Result<OwnedUserId> {
	let token = token.ok_or_else(|| err!(Request(Forbidden("Missing login token"))))?;

	services
		.users
		.find_from_login_token(token, page.into())
		.await
		.map_err(|_| err!(Request(Forbidden("Invalid or expired login token"))))
}

async fn consume_login_token_with_provider(
	services: &Services,
	token: Option<&str>,
	page: ReturnPage,
) -> Result<LoginToken> {
	let token = token.ok_or_else(|| err!(Request(Forbidden("Missing login token"))))?;

	services
		.users
		.find_login_token_with_provider(token, page.into())
		.await
		.map_err(|_| err!(Request(Forbidden("Invalid or expired login token"))))
}

/// Verify a login token without consuming it; it is consumed later when the
/// confirmation form is submitted.
async fn peek_login_token(
	services: &Services,
	token: Option<&str>,
	page: ReturnPage,
) -> Result<OwnedUserId> {
	let token = token.ok_or_else(|| err!(Request(Forbidden("Missing login token"))))?;

	services
		.users
		.peek_login_token(token, page.into())
		.await
		.map_err(|_| err!(Request(Forbidden("Invalid or expired login token"))))
}

async fn peek_login_token_with_provider(
	services: &Services,
	token: Option<&str>,
	page: ReturnPage,
) -> Result<LoginToken> {
	let token = token.ok_or_else(|| err!(Request(Forbidden("Missing login token"))))?;

	services
		.users
		.peek_login_token_with_provider(token, page.into())
		.await
		.map_err(|_| err!(Request(Forbidden("Invalid or expired login token"))))
}

fn native_url(services: &Services, params: &[(&str, &str)]) -> Result<Url> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/');

	Url::parse_with_params(&format!("{base}/_tuwunel/oidc/native"), params)
		.map_err(|_| err!(error!("Failed to build native login URL")))
}

/// Builds the address that signs a user in through a provider, which hands the
/// browser back to one of our own pages.
///
/// The page receives `params`. With an `action`, the provider is asked for that
/// screen, such as its sign-up one, if its configuration has the hint
/// forwarded.
fn sso_url(
	services: &Services,
	idp_id: Option<&str>,
	page: ReturnPage,
	params: &[(&str, &str)],
	action: Option<&str>,
) -> Result<Url> {
	let idp_id = idp_id
		.map(url_encode)
		.ok_or_else(|| err!(Config("identity_provider", "No identity provider configured")))?;

	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/');
	let callback = page
		.url(base, params.iter().copied())
		.map_err(|_| err!(error!("Failed to build callback URL")))?;

	let url = format!("{base}/_matrix/client/v3/login/sso/redirect/{idp_id}");
	let action = action.map(|action| ("action", action));
	let params = once(("redirectUrl", callback.as_str())).chain(action);

	Url::parse_with_params(&url, params).map_err(|_| err!(error!("Failed to build SSO URL")))
}

/// Links to a client's own terms and privacy policy, for a page that asks a
/// user to approve it.
///
/// The client chose the addresses. Registration takes only `https` ones, which
/// is checked again here for a client registered before that was so.
fn policy_links(client: Option<&ClientRegistration>) -> String {
	let link = |(name, uri): (&str, Option<&String>)| {
		let url = uri.map(String::as_str).and_then(parse_https)?;
		let href = escape_template_value(url.as_str());

		let html =
			format!(r#"<a href="{href}" target="_blank" rel="noopener noreferrer">{name}</a>"#);

		Some(html)
	};

	let links = [
		("Terms of service", client.and_then(|client| client.tos_uri.as_ref())),
		("Privacy policy", client.and_then(|client| client.policy_uri.as_ref())),
	]
	.into_iter()
	.filter_map(link)
	.join(" · ");

	if links.is_empty() {
		return links;
	}

	format!(r#"<p class="auth-nav">{links}</p>"#)
}

/// A page that sends the browser on to `url` by refresh, with a link for a
/// browser that does not refresh.
///
/// Chromium enforces a page's `form-action 'self'` across the redirects after
/// a form submission. Answering one with this page instead ends that
/// navigation here, so the refresh starts a navigation of its own.
fn refresh_html(url: &str) -> String { REFRESH_HTML.replace("{href}", &html_escape(url)) }

static REFRESH_HTML: &str = r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		<meta charset="UTF-8">
		<meta http-equiv="refresh" content="0; URL={href}">
		<title>Continue</title>
	</head>
	<body>
		<p>Continue signing in.</p>
		<a href="{href}">Continue</a>
	</body>
</html>"#;

mod_ctor! {}
mod_dtor! {}
