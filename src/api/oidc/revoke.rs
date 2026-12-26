use axum::{
	body::Body,
	extract::{Form, State, rejection::FormRejection},
	response::{IntoResponse, Response},
};
use http::{
	HeaderValue, StatusCode,
	header::{CACHE_CONTROL, PRAGMA},
};
use serde::Deserialize;
use tuwunel_core::error;
use tuwunel_service::Services;

use super::{oauth_error, oauth_form};

/// MSC4254 / RFC7009 token revocation request body
/// (`application/x-www-form-urlencoded`).
///
/// A `token_type_hint` is ignored, as RFC 7009 §2.1 allows: a token is found
/// whatever its type. `client_id` is accepted but not validated: per MSC4254 the server SHOULD
/// revoke even when `client_id` is missing or does not match, since
/// secret-scanning tools rely on this to neutralise leaked tokens.
#[derive(Debug, Deserialize)]
pub(crate) struct RevokeRequest {
	token: Option<String>,

	#[serde(default, rename = "client_id")]
	_client_id: Option<String>,
}

/// `POST /_tuwunel/oidc/revoke`
///
/// MSC4254: OAuth 2.0 Token Revocation per RFC7009. Revokes both the access
/// and refresh tokens associated with the supplied token.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn revoke_route(
	State(services): State<crate::State>,
	form: Result<Form<RevokeRequest>, FormRejection>,
) -> impl IntoResponse {
	let response = match oauth_form(form) {
		| Ok(body) => revoke(&services, body)
			.await
			.unwrap_or_else(|err| err),

		| Err(refusal) => refusal,
	};

	with_cache_headers(response)
}

async fn revoke(services: &Services, body: RevokeRequest) -> Result<Response, Response> {
	let token = body
		.token
		.filter(|t| !t.is_empty())
		.ok_or_else(|| {
			oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "token parameter is required")
		})?;

	// RFC7009 §2.2: invalid or unknown tokens still produce a 200 OK.
	// An expired token still revokes: a client may log out with that alone.
	let unread = |error| {
		error!(%error, "Failed to revoke a token");

		let description = "An internal error occurred";

		oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", description)
	};

	services
		.users
		.revoke_session(&token)
		.await
		.map_err(unread)?;

	Ok(Response::builder()
		.status(StatusCode::OK)
		.body(Body::empty())
		.expect("empty 200 OK builds"))
}

fn with_cache_headers(mut response: Response) -> Response {
	let headers = response.headers_mut();
	headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
	headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
	response
}
