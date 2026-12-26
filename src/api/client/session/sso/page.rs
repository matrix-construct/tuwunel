//! Pages a browser meets on its way through single sign-on.
//!
//! None of them runs a script. Whatever a request or a provider contributes to
//! one is escaped.

use axum::response::{Html, IntoResponse, Response};
use http::{
	StatusCode,
	header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, HeaderValue, REFERRER_POLICY},
};
use ruma::{UserId, api::client::session::SsoRedirectAction};
use serde_html_form::to_string as to_form_string;
use tuwunel_core::utils::{html::escape_template_value as escape, url::url_encode};
use tuwunel_service::Services;
use url::{Position, Url};

use crate::router::{ACCOUNT_HEAD, provider_links};

const POLICY: &str =
	"default-src 'none'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'";

/// Lists every provider for a user whose client named none.
///
/// Each link carries the client's address and action on, so the choice changes
/// nothing else about the sign-in.
pub(super) fn choice(
	services: &Services,
	redirect_url: &Url,
	action: Option<&SsoRedirectAction>,
) -> Response {
	let address = ("redirectUrl", redirect_url.as_str());
	let query = match action.map(SsoRedirectAction::as_str) {
		| None => to_form_string([address]),
		| Some(action) => to_form_string([address, ("action", action)]),
	}
	.expect("string pairs make a form");

	let links = services
		.config
		.identity_provider
		.values()
		.map(|provider| {
			let id = url_encode(provider.id());
			let address = format!("/_matrix/client/v3/login/sso/redirect/{id}?{query}");

			(address, provider.display_name())
		});

	let providers = provider_links("Continue with", links);
	let html = format!(
		r#"<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Choose how to sign in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card" aria-labelledby="auth-title">
			<h1 id="auth-title">Choose how to sign in</h1>
			<p class="auth-description">This server accepts sign-ins from several providers.</p>
			{providers}
		</main>
	</body>
</html>"#
	);

	respond(StatusCode::OK, html)
}

/// Asks the user to confirm that the sign-in may go on to `redirect_url`.
///
/// The form goes to the page's own path, which a proxy serving the page also
/// forwards.
pub(super) fn confirmation(user_id: &UserId, redirect_url: &Url, ticket: &str) -> Response {
	let user = escape(user_id.as_str());
	let target = escape(&redirect_url[..Position::AfterPath]);
	let address = escape(redirect_url.as_str());
	let html = format!(
		r#"<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Continue sign-in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card auth-complete" aria-labelledby="auth-title">
			<h1 id="auth-title">Continue sign-in</h1>
			<p class="auth-description">
				You are signing in as <strong>{user}</strong> to <strong>{target}</strong>.
			</p>
			<p class="auth-description">Continue only if you started this sign-in.</p>
			<form class="auth-form" method="POST" action="?">
				<input type="hidden" name="ticket" value="{ticket}">
				<input type="hidden" name="redirectUrl" value="{address}">
				<button type="submit">Continue</button>
			</form>
		</main>
	</body>
</html>"#
	);

	respond(StatusCode::OK, html)
}

/// Sends the browser on to `address` by refresh.
///
/// The link lets users continue if their browser ignores the refresh, as it may
/// for an app's own scheme.
pub(super) fn way_back(address: &str) -> Response {
	let address = escape(address);
	let html = format!(
		r#"<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<meta http-equiv="refresh" content="0; URL={address}">
		<title>Finish signing in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card auth-complete" aria-labelledby="auth-title">
			<h1 id="auth-title">Finish signing in</h1>
			<p class="auth-description">Continue to your app to complete sign-in.</p>
			<a class="auth-continue-link" href="{address}">Continue</a>
		</main>
	</body>
</html>"#
	);

	respond(StatusCode::OK, html)
}

/// Shows that a sign-in cannot go on, and why.
///
/// The browser is at this server and not at the client, so nothing else would
/// tell the user.
pub(super) fn refusal(status: StatusCode, message: &str) -> Response {
	let message = escape(message);
	let html = format!(
		r#"<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Sign-in failed · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card auth-complete" aria-labelledby="auth-title">
			<h1 id="auth-title">Sign-in failed</h1>
			<p class="auth-description">{message}</p>
		</main>
	</body>
</html>"#
	);

	respond(status, html)
}

/// Answers with a page that no cache keeps, no site frames and no script runs
/// in.
///
/// Its policy names no `form-action`: browsers hold a form's later navigations to
/// it too, which would stop the way back to the client.
fn respond(status: StatusCode, html: String) -> Response {
	let headers = [
		(CACHE_CONTROL, HeaderValue::from_static("no-store")),
		(REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
		(CONTENT_SECURITY_POLICY, HeaderValue::from_static(POLICY)),
	];

	(status, headers, Html(html)).into_response()
}
