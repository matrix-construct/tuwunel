use axum::response::{IntoResponse, Response};
use http::{
	StatusCode,
	header::{CACHE_CONTROL, CONTENT_TYPE},
};
use ruma::api::client::uiaa::{AuthType, UiaaInfo};
use serde_json::{Value as JsonValue, from_str as from_json_str};
use tuwunel_core::{Error, Result, err, utils::url::url_encode};
use tuwunel_service::Services;

use crate::session::uiaa_fallback::{done, respond, unavailable};

/// Shows the button that leads to the identity provider of a session, or that
/// the sign-in there is done.
///
/// A session that single sign-on cannot complete gets no button. The session is
/// found by a scan, since its ID alone does not name the user it belongs to.
#[tracing::instrument(level = "debug", skip_all)]
pub(in crate::session) async fn sso_page(services: &Services, session: &str) -> Response {
	let info = services
		.uiaa
		.get_uiaa_session_by_session_id(session)
		.await
		.map(|(.., info)| info)
		.filter(|info| {
			info.flows
				.iter()
				.any(|flow| flow.stages.contains(&AuthType::Sso))
		});

	match info {
		| None => unavailable(),
		| Some(info) if info.completed.contains(&AuthType::Sso) => done(),
		| Some(info) => required(&info, session).unwrap_or_else(Error::into_response),
	}
}

/// Shows the button that leads to the provider bound to the session.
///
/// `auth_uiaa` offers single sign-on only with one, so a session without it is a
/// fault, and any other provider would be a guess.
fn required(info: &UiaaInfo, session: &str) -> Result<Response> {
	let params: JsonValue = info
		.params
		.as_ref()
		.and_then(|params| from_json_str(params.get()).ok())
		.unwrap_or_default();

	let provider = params["m.login.sso"]["identity_providers"][0]["id"]
		.as_str()
		.map(url_encode)
		.ok_or_else(|| {
			err!(Request(Forbidden(
				"No SSO provider bound to this UIAA session; cannot complete re-authentication"
			)))
		})?;

	let session = url_encode(session);
	let address =
		format!("/_matrix/client/v3/login/sso/redirect/{provider}?redirectUrl=uiaa:{session}");

	let html = include_str!("required.html").replace("{{url_str}}", &address);

	Ok(respond(StatusCode::OK, html))
}

const COMPLETE_JS: &str = include_str!("complete.js");

pub(crate) async fn sso_complete_js_route() -> impl IntoResponse {
	let content_type = (CONTENT_TYPE, "application/javascript; charset=utf-8");
	let cache_control = (CACHE_CONTROL, "no-cache");

	([content_type, cache_control], COMPLETE_JS)
}

const SSO_CSS: &str = include_str!("sso.css");

pub(crate) async fn sso_css_route() -> impl IntoResponse {
	let content_type = (CONTENT_TYPE, "text/css; charset=utf-8");
	let cache_control = (CACHE_CONTROL, "no-cache");

	([content_type, cache_control], SSO_CSS)
}
