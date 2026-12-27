mod consent;
mod entry;
mod error;
mod result;

use std::net::IpAddr;

use axum::{
	Json,
	extract::{Form, Request, State, rejection::FormRejection},
	response::{Html, IntoResponse, Redirect, Response},
};
use axum_extra::extract::cookie::CookieJar;
use http::{
	StatusCode,
	header::{CACHE_CONTROL, PRAGMA, REFERRER_POLICY},
};
use ruma::UserId;
use serde::Deserialize;
use serde_json::json;
use tuwunel_core::{Err, Error, Result, err};
use tuwunel_service::{
	Services,
	oauth::server::{
		DEVICE_GRANT_INTERVAL_SECS, DEVICE_GRANT_LIFETIME, ReturnPage, format_user_code,
	},
	users::LoginProviderId,
};
use url::Url;

use self::{
	consent::{Consent, consent_html},
	entry::entry_html,
	error::error_html,
	result::result_html,
};
use super::{
	browser_session::{removal_cookie, session_token, session_user},
	consume_login_token_with_provider, invalid_scope, login_token_url, oauth_error, oauth_form,
	oauth_limited, peek_login_token_with_provider, policy_links, refresh_html, requested_scope,
	require_account_usable, sso_redirect_url, url_encode,
};
use crate::ClientIp;

const LIMITED: &str = "Too many requests. Please wait and try again.";

static DEVICE_HEAD: &str = r#"
	<meta charset="UTF-8">
	<link rel="stylesheet" href="/_tuwunel/oidc/account.css">
"#;

#[derive(Debug, Deserialize)]
pub(crate) struct DeviceAuthRequest {
	client_id: Option<String>,
	scope: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DeviceVerifyParams {
	user_code: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct DeviceCallbackParams {
	user_code: Option<String>,

	#[serde(rename = "loginToken")]
	login_token: Option<String>,

	action: Option<String>,
}

/// RFC 8628 §3.1: the device authorization endpoint. Mints a `device_code` /
/// `user_code` pair and returns the verification URIs for the user.
pub(crate) async fn device_authorization_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	form: Result<Form<DeviceAuthRequest>, FormRejection>,
) -> impl IntoResponse {
	let inner = if let Err(limited) = services.oauth.check_device_rate_limit(client) {
		oauth_limited(&limited, "Too many requests")
	} else {
		match oauth_form(form) {
			| Ok(body) => device_authorization(&services, &body)
				.await
				.unwrap_or_else(device_authorization_error),

			| Err(refusal) => refusal,
		}
	};

	([(CACHE_CONTROL, "no-store"), (PRAGMA, "no-cache")], inner).into_response()
}

async fn device_authorization(services: &Services, body: &DeviceAuthRequest) -> Result<Response> {
	let client_id = body
		.client_id
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("client_id is required"))))?;

	let server = services.oauth.get_server()?;
	if server.get_client(client_id).await.is_err() {
		return Ok(oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "Unknown client_id"));
	}

	let scope = body.scope.as_deref().unwrap_or_default();

	if let Err(error) = requested_scope(services, scope) {
		return Ok(invalid_scope(&error));
	}

	let grant = server.create_device_grant(client_id, scope);
	let user_code = format_user_code(&grant.user_code);

	let issuer = server.issuer_url()?;
	let base = issuer.trim_end_matches('/');
	let verification_uri = format!("{base}/_tuwunel/oidc/device");
	let verification_uri_complete =
		format!("{verification_uri}?user_code={}", url_encode(&user_code));

	let response = json!({
		"device_code": grant.device_code,
		"user_code": user_code,
		"verification_uri": verification_uri,
		"verification_uri_complete": verification_uri_complete,
		"expires_in": DEVICE_GRANT_LIFETIME.as_secs(),
		"interval": DEVICE_GRANT_INTERVAL_SECS,
	});

	Ok(Json(response).into_response())
}

#[expect(clippy::needless_pass_by_value)]
fn device_authorization_error(e: Error) -> Response {
	if !e.status_code().is_client_error() {
		return oauth_error(
			StatusCode::INTERNAL_SERVER_ERROR,
			"server_error",
			"An internal error occurred",
		);
	}

	oauth_error(StatusCode::BAD_REQUEST, "invalid_request", &e.sanitized_message())
}

/// RFC 8628 §3.3: the `verification_uri`.
///
/// Shows a user-code entry form, or sends the user through native or SSO
/// authentication before consent; a browser already signed in goes straight to
/// consent.
pub(crate) async fn get_device_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	cookies: CookieJar,
	request: Request,
) -> impl IntoResponse {
	if let Err(limited) = services.oauth.check_device_rate_limit(client) {
		return limited_page(&limited, entry_html(Some(LIMITED)));
	}

	let params: DeviceVerifyParams =
		match serde_html_form::from_str(request.uri().query().unwrap_or_default()) {
			| Err(e) => return device_error_response(&e.into()),
			| Ok(params) => params,
		};

	let user_code = params.user_code.as_deref();

	match handle_device_verify(&services, user_code, session_token(&cookies)).await {
		| Ok(response) => response,
		| Err(e) => device_error_response(&e),
	}
}

fn limited_page(limited: &Error, html: String) -> Response {
	let page = device_html_response(StatusCode::TOO_MANY_REQUESTS, html);

	(limited.retry_after_header(), page).into_response()
}

async fn handle_device_verify(
	services: &Services,
	user_code: Option<&str>,
	session: Option<&str>,
) -> Result<Response> {
	let Some(user_code) = user_code.filter(|code| !code.is_empty()) else {
		return Ok(device_html_response(StatusCode::OK, entry_html(None)));
	};

	// Validating the code before authentication exposes the RFC 8628 §5.1
	// brute-force oracle, so defer it to the authenticated callback.
	if let Some(user_id) = session_user(services, session).await {
		return device_session_redirect(services, user_code, user_id);
	}

	match services.config.authentication.oidc.native_auth {
		| true => device_native_redirect(services, user_code),
		| false => {
			let idp_id = services.oauth.providers.get_default_id();

			device_sso_handoff(services, user_code, idp_id.as_deref())
		},
	}
}

/// Sends a signed-in browser to consent as a password sign-in would.
///
/// The fresh login token stands in for the one the password page would mint.
/// The code is not looked at here; the callback checks it once the user is
/// known.
fn device_session_redirect(
	services: &Services,
	user_code: &str,
	user_id: &UserId,
) -> Result<Response> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let params = [("user_code", user_code)];
	let callback_url =
		login_token_url(services, user_id, &issuer, ReturnPage::Device, &params)
			.map_err(|_| err!(Request(InvalidParam("Failed to build device callback URL"))))?;

	Ok(device_redirect_response(Redirect::to(callback_url.as_str())))
}

fn device_native_redirect(services: &Services, user_code: &str) -> Result<Response> {
	let native_url = device_native_url(services, user_code)?;

	Ok(device_redirect_response(Redirect::temporary(native_url.as_str())))
}

fn device_native_url(services: &Services, user_code: &str) -> Result<Url> {
	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/');

	Url::parse(&format!("{base}/_tuwunel/oidc/native"))
		.map(|mut url| {
			url.query_pairs_mut()
				.append_pair("user_code", user_code);
			url
		})
		.map_err(|_| err!(Request(InvalidParam("Failed to build native login URL"))))
}

/// Sends a code typed into the entry form on to the provider from a page of
/// our own.
///
/// Chromium holds every redirect after a form submission to the entry page's
/// `form-action 'self'`, so a redirect toward the provider's origin is
/// blocked. The page's refresh is a navigation of its own.
fn device_sso_handoff(
	services: &Services,
	user_code: &str,
	idp_id: Option<&str>,
) -> Result<Response> {
	device_sso_url(services, user_code, idp_id)
		.map(|sso_url| refresh_html(sso_url.as_str()))
		.map(|html| device_html_response(StatusCode::OK, html))
}

pub(super) fn device_sso_redirect(
	services: &Services,
	user_code: &str,
	idp_id: Option<&str>,
) -> Result<Response> {
	device_sso_url(services, user_code, idp_id)
		.map(|sso_url| Redirect::temporary(sso_url.as_str()))
		.map(device_redirect_response)
}

fn device_sso_url(services: &Services, user_code: &str, idp_id: Option<&str>) -> Result<Url> {
	let idp_id = idp_id
		.ok_or_else(|| err!(Config("identity_provider", "No identity provider configured")))?;

	let issuer = services.oauth.get_server()?.issuer_url()?;
	let base = issuer.trim_end_matches('/');
	let callback_url = ReturnPage::Device
		.url(base, [("user_code", user_code)])
		.map_err(|_| err!(Request(InvalidParam("Failed to build device callback URL"))))?;

	sso_redirect_url(base, idp_id, &callback_url, None)
}

/// The authentication return target: renders consent for the authenticated
/// user.
pub(crate) async fn get_device_callback_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	request: Request,
) -> impl IntoResponse {
	if let Some(refusal) = limited_callback(&services, client) {
		return refusal;
	}

	let params: DeviceCallbackParams =
		match serde_html_form::from_str(request.uri().query().unwrap_or_default()) {
			| Err(e) => return device_error_response(&e.into()),
			| Ok(params) => params,
		};

	match handle_device_callback_get(&services, params).await {
		| Ok(html) => device_html_response(StatusCode::OK, html),
		| Err(e) => device_error_response(&e),
	}
}

/// Refuses either form of the callback to a client past the device limit.
///
/// Both answer with the same page, and a client within the limit gets none.
fn limited_callback(services: &Services, client: IpAddr) -> Option<Response> {
	let limited = services
		.oauth
		.check_device_rate_limit(client)
		.err()?;

	limited_page(&limited, error_html(LIMITED)).into()
}

async fn handle_device_callback_get(
	services: &Services,
	params: DeviceCallbackParams,
) -> Result<String> {
	let token = params.login_token.as_deref();
	let login = peek_login_token_with_provider(services, token, ReturnPage::Device).await?;
	let user_id = login.user_id;

	let user_code = params.user_code.as_deref().unwrap_or_default();
	let server = services.oauth.get_server()?;

	// A failed guess burns the login token (RFC 8628 §5.1; see
	// verify_device_grant).
	let grant = match server
		.verify_device_grant(user_code, &user_id, login.idp_id.as_deref())
		.await
	{
		| Ok(grant) => grant,
		| Err(e) => {
			consume_login_token_with_provider(services, token, ReturnPage::Device)
				.await
				.ok();

			return Err(e);
		},
	};

	let client = server.get_client(&grant.client_id).await.ok();
	let client_label = client
		.as_ref()
		.and_then(|client| client.client_name.as_deref())
		.unwrap_or(&grant.client_id);

	let consent = Consent {
		user_id: &user_id,
		client_label,
		user_code: &grant.user_code,
		scope: &grant.scope,
		links: &policy_links(client.as_ref()),
		login_token: token.unwrap_or_default(),
		switch: services.config.authentication.oidc.native_auth,
	};

	Ok(consent_html(consent))
}

pub(crate) async fn post_device_callback_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	cookies: CookieJar,
	Form(body): Form<DeviceCallbackParams>,
) -> impl IntoResponse {
	if let Some(refusal) = limited_callback(&services, client) {
		return refusal;
	}

	match handle_device_callback_post(&services, body, session_token(&cookies)).await {
		| Ok(response) => response,
		| Err(e) => device_error_response(&e),
	}
}

async fn handle_device_callback_post(
	services: &Services,
	body: DeviceCallbackParams,
	session: Option<&str>,
) -> Result<Response> {
	let user_code = body.user_code.as_deref().unwrap_or_default();
	let action = body.action.as_deref().unwrap_or_default();
	let token = body.login_token.as_deref();
	let login = consume_login_token_with_provider(services, token, ReturnPage::Device).await?;
	let user_id = login.user_id;
	let idp_id = login.idp_id.map(LoginProviderId::into_string);
	let server = services.oauth.get_server()?;

	match action {
		| "approve" => {
			require_account_usable(services, &user_id).await?;

			server
				.approve_device_grant(user_code, user_id, idp_id)
				.await?;

			let html = result_html(
				"Device approved",
				"You have signed in. Return to your device; it will continue automatically.",
			);

			Ok(device_html_response(StatusCode::OK, html))
		},

		| "deny" => {
			server
				.deny_device_grant(user_code, user_id, idp_id)
				.await?;

			let html = result_html(
				"Sign-in denied",
				"The sign-in request was denied. You can close this page.",
			);

			Ok(device_html_response(StatusCode::OK, html))
		},

		| "switch" => {
			server
				.release_device_grant(user_code, &user_id, idp_id.as_deref())
				.await?;

			if let Some(session) = session {
				services
					.users
					.end_browser_session(session, &user_id);
			}

			let native_url = device_native_url(services, user_code)?;
			let redirect = device_redirect_response(Redirect::to(native_url.as_str()));

			Ok((removal_cookie(), redirect).into_response())
		},

		| _ => Err!(Request(InvalidParam("Unknown action"))),
	}
}

fn device_redirect_response(redirect: Redirect) -> Response {
	([(CACHE_CONTROL, "no-store"), (REFERRER_POLICY, "no-referrer")], redirect).into_response()
}

fn device_html_response(status: StatusCode, html: String) -> Response {
	let headers = [(CACHE_CONTROL, "no-store"), (REFERRER_POLICY, "no-referrer")];

	(status, headers, Html(html)).into_response()
}

fn device_error_response(error: &Error) -> Response {
	device_html_response(error.status_code(), error_html(&error.sanitized_message()))
}
