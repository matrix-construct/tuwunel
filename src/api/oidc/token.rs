use std::{net::IpAddr, time::Duration};

use axum::{
	Json,
	body::Body,
	extract::{Form, State, rejection::FormRejection},
	response::IntoResponse,
};
use http::{
	Response, StatusCode,
	header::{CACHE_CONTROL, PRAGMA},
};
use ruma::{OwnedDeviceId, UserId, api::error::ErrorKind};
use serde::Deserialize;
use serde_json::json;
use tuwunel_core::{Error, Result, err, info, utils::time::now, warn};
use tuwunel_service::{
	Services,
	antispam::Login,
	oauth::server::{DEVICE_CODE_GRANT, DeviceGrantPoll, IdTokenClaims, Server},
	users::{NewDevice, device::generate_refresh_token},
};

use super::{
	invalid_scope, oauth_error, oauth_form, oauth_limited, requested_scope,
	require_account_usable,
};
use crate::{ClientIp, UserAgent};

#[derive(Debug, Deserialize)]
pub(crate) struct TokenRequest {
	grant_type: String,
	code: Option<String>,
	redirect_uri: Option<String>,
	client_id: Option<String>,
	code_verifier: Option<String>,
	refresh_token: Option<String>,
	device_code: Option<String>,
	#[serde(rename = "scope")]
	_scope: Option<String>,
}

/// An authenticated grant ready to mint tokens.
struct ApprovedGrant<'a> {
	client_id: &'a str,
	scope: &'a str,
	user_id: &'a UserId,
	nonce: Option<String>,
	idp_id: Option<String>,
	requester: Requester<'a>,
}

/// Where a token request came from, for the antispam login check.
///
/// Neither field shapes a successful token response; they travel with the
/// grant only so `issue_tokens` can send them to the receivers.
#[derive(Clone, Copy)]
struct Requester<'a> {
	ip: IpAddr,
	user_agent: Option<&'a str>,
}

pub(crate) async fn token_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	user_agent: UserAgent,
	form: Result<Form<TokenRequest>, FormRejection>,
) -> impl IntoResponse {
	let requester = Requester {
		ip: client,
		user_agent: user_agent.as_str(),
	};

	// RFC 6749 §5.1 and §5.2 require Cache-Control: no-store and Pragma: no-cache
	// on all token endpoint responses (success and error).
	let inner = if let Err(limited) = services.oauth.check_rate_limit(client) {
		oauth_limited(&limited, "Too many token requests")
	} else {
		match oauth_form(form) {
			| Ok(body) => grant_tokens(&services, &body, requester).await,
			| Err(refusal) => refusal,
		}
	};

	let mut response = inner.into_response();
	let headers = response.headers_mut();
	headers.insert(CACHE_CONTROL, http::HeaderValue::from_static("no-store"));
	headers.insert(PRAGMA, http::HeaderValue::from_static("no-cache"));
	response
}

#[tracing::instrument(level = "debug", skip_all)]
async fn grant_tokens(
	services: &Services,
	body: &TokenRequest,
	requester: Requester<'_>,
) -> Response<Body> {
	match body.grant_type.as_str() {
		| "authorization_code" => token_authorization_code(services, body, requester)
			.await
			.unwrap_or_else(token_error_response),

		| "refresh_token" => token_refresh(services, body)
			.await
			.unwrap_or_else(token_error_response),

		| DEVICE_CODE_GRANT => token_device_code(services, body, requester)
			.await
			.unwrap_or_else(token_error_response),

		| _ => oauth_error(
			StatusCode::BAD_REQUEST,
			"unsupported_grant_type",
			"Unsupported grant_type",
		),
	}
}

async fn token_authorization_code(
	services: &Services,
	body: &TokenRequest,
	requester: Requester<'_>,
) -> Result<Response<Body>> {
	let code = body
		.code
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("code is required"))))?;

	let redirect_uri = body
		.redirect_uri
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("redirect_uri is required"))))?;

	let client_id = body
		.client_id
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("client_id is required"))))?;

	let require_pkce = services
		.server
		.config
		.authentication
		.oidc
		.require_pkce;

	let session = services
		.oauth
		.get_server()?
		.exchange_auth_code(
			code,
			client_id,
			redirect_uri,
			body.code_verifier.as_deref(),
			require_pkce,
		)
		.await?;

	let grant = ApprovedGrant {
		client_id: &session.client_id,
		scope: &session.scope,
		user_id: &session.user_id,
		nonce: session.nonce,
		idp_id: session.idp_id,
		requester,
	};

	issue_tokens(services, grant).await
}

/// Polls the device-code grant (RFC 8628 §3.4).
///
/// Every outcome but approval maps to a §3.5 error code.
async fn token_device_code(
	services: &Services,
	body: &TokenRequest,
	requester: Requester<'_>,
) -> Result<Response<Body>> {
	let device_code = body
		.device_code
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("device_code is required"))))?;

	let client_id = body
		.client_id
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("client_id is required"))))?;

	match services
		.oauth
		.get_server()?
		.poll_device_grant(device_code, client_id)
		.await?
	{
		| DeviceGrantPoll::Pending => Ok(oauth_error(
			StatusCode::BAD_REQUEST,
			"authorization_pending",
			"The user has not yet completed authorization",
		)),

		| DeviceGrantPoll::SlowDown => Ok(oauth_error(
			StatusCode::BAD_REQUEST,
			"slow_down",
			"Polling too often; wait five seconds longer between requests",
		)),

		| DeviceGrantPoll::Denied => Ok(oauth_error(
			StatusCode::BAD_REQUEST,
			"access_denied",
			"The authorization request was denied",
		)),

		| DeviceGrantPoll::Expired => Ok(oauth_error(
			StatusCode::BAD_REQUEST,
			"expired_token",
			"The device code has expired",
		)),

		| DeviceGrantPoll::Approved(approved) => {
			let grant = ApprovedGrant {
				client_id: &approved.client_id,
				scope: &approved.scope,
				user_id: &approved.user_id,
				nonce: None,
				idp_id: approved.idp_id,
				requester,
			};

			issue_tokens(services, grant).await
		},
	}
}

/// Mint the access token, refresh token and device for an authenticated grant,
/// honoring the MSC2967 device scope and emitting the OAuth token response.
async fn issue_tokens(services: &Services, grant: ApprovedGrant<'_>) -> Result<Response<Body>> {
	let ApprovedGrant {
		client_id,
		scope,
		user_id,
		nonce,
		idp_id,
		requester,
	} = grant;

	require_account_usable(services, user_id).await?;

	let (granted_scope, requested_device_id) = match requested_scope(services, scope) {
		| Ok(narrowed) => narrowed,
		| Err(error) => return Ok(invalid_scope(&error)),
	};

	let requested_device: Option<OwnedDeviceId> = requested_device_id
		.as_deref()
		.map(OwnedDeviceId::from);

	let (access_token, expires_in) = services.users.generate_access_token(true);
	let refresh_token = generate_refresh_token();
	let client_name = services
		.oauth
		.get_server()?
		.get_client(client_id)
		.await
		.ok()
		.and_then(|c| c.client_name);

	// A native grant carries an empty provider, which is no provider.
	let idp_id = idp_id.filter(|idp| !idp.is_empty());
	let device_id = requested_device.as_deref();
	let display_name = client_name.as_deref();
	let login = Login {
		user_id,
		device_id,
		initial_display_name: display_name,
		user_agent: requester.user_agent,
		ip: requester.ip,
		auth_provider_id: idp_id.as_deref(),
	};

	services
		.antispam
		.check_login_for_spam(login, require_account_usable(services, user_id))
		.await?;

	let device_display_name = display_name.unwrap_or("OIDC Client");

	let iss = services.oauth.get_server()?.issuer_url()?;
	let id_token = granted_scope
		.contains("openid")
		.then(|| {
			let now = now().as_secs();
			let claims = IdTokenClaims {
				iss,
				sub: user_id.to_string(),
				aud: client_id.to_owned(),
				exp: now.saturating_add(3600),
				iat: now,
				nonce,
				at_hash: Some(Server::at_hash(&access_token)),
			};

			services
				.oauth
				.get_server()?
				.sign_id_token(&claims)
		})
		.transpose()?;

	let new_device = NewDevice {
		device_id,
		access_token: Some(&access_token),
		expires_in,
		refresh_token: Some(&refresh_token),
		initial_device_display_name: Some(device_display_name),
		..Default::default()
	};

	let device_id = services
		.users
		.create_device(user_id, new_device)
		.await?;

	// Tag the device with the IdP that authenticated it; a native (local
	// account) grant carries no provider, so the device stays untagged.
	if let Some(idp_id) = idp_id {
		services
			.users
			.mark_oidc_device(user_id, &device_id, &idp_id);
	}

	info!("{user_id} logged in via OIDC on {device_id} ({device_display_name})");

	// MSC2967: echo a server-chosen device id back in the scope when the client
	// omitted one.
	let scope = if requested_device.is_some() {
		granted_scope
	} else {
		warn!(%user_id, %device_id, "OIDC client omitted the device scope; generated a device id");

		let sep = if granted_scope.is_empty() { "" } else { " " };
		format!("{granted_scope}{sep}urn:matrix:client:device:{device_id}")
	};

	let mut response = json!({
		"access_token": access_token,
		"refresh_token": refresh_token,
		"scope": scope,
		"token_type": "Bearer",
	});

	if let Some(id_token) = id_token {
		response["id_token"] = json!(id_token);
	}

	if let Some(expires_in) = expires_in {
		response["expires_in"] = json!(expires_in.as_secs());
	}

	Ok(Json(response).into_response())
}

async fn token_refresh(services: &Services, body: &TokenRequest) -> Result<Response<Body>> {
	let presented = body
		.refresh_token
		.as_deref()
		.ok_or_else(|| err!(Request(InvalidParam("refresh_token is required"))))?;

	let token = services
		.users
		.classify_refresh_token(presented)
		.await;

	let (user_id, _) = token.recognized_owner()?;

	let (access_token, expires_in) = services.users.generate_access_token(true);
	let refresh_token = services
		.users
		.rotate_refresh_token(
			&token,
			presented,
			(&access_token, expires_in),
			services.users.deactivated_check(user_id),
		)
		.await?;

	token_refresh_response(&access_token, &refresh_token, expires_in)
}

fn token_refresh_response(
	access_token: &str,
	refresh_token: &str,
	expires_in: Option<Duration>,
) -> Result<Response<Body>> {
	let mut response = json!({
		"access_token": access_token,
		"refresh_token": refresh_token,
		"token_type": "Bearer",
	});

	if let Some(expires_in) = expires_in {
		response["expires_in"] = json!(expires_in.as_secs());
	}

	Ok(Json(response).into_response())
}

/// Names an error by its RFC 6749 §5.2 code.
///
/// A missing or malformed parameter is `invalid_request`, and any other fault of
/// the client's `invalid_grant`, the one code on which clients end a session. A
/// fault of ours is a 500 `server_error` without detail.
#[expect(clippy::needless_pass_by_value)]
fn token_error_response(e: Error) -> Response<Body> {
	if !e.status_code().is_client_error() {
		return oauth_error(
			StatusCode::INTERNAL_SERVER_ERROR,
			"server_error",
			"An internal error occurred",
		);
	}

	let code = match e.kind() {
		| ErrorKind::InvalidParam => "invalid_request",
		| _ => "invalid_grant",
	};

	oauth_error(StatusCode::BAD_REQUEST, code, &e.sanitized_message())
}
