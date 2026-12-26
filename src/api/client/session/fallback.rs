//! The login fallback page, for a client that knows none of the login types.
//!
//! A client opens it in a web view and takes the answer of `POST /login` from
//! its script. The server writes nothing of the request into the page: the
//! script reads the query itself and posts to this server alone.

use std::borrow::Cow;

use axum::{
	extract::State,
	response::{Html, IntoResponse},
};
use const_str::format as const_format;
use http::header::{
	CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderValue, REFERRER_POLICY,
};
use ruma::api::client::session::get_login_types::v3::{LoginType, SsoLoginType};
use tuwunel_core::utils::url::url_encode;

use super::login_types;
use crate::router::{ACCOUNT_HEAD, provider_links};

/// Lets the page run its own script and reach this server, and nothing else.
///
/// The script takes the form's submission, so the browser may never send the
/// form itself.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src \
                      'self'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'";

const REDIRECT: &str = "/_matrix/client/v3/login/sso/redirect";

static LOGIN_HTML: &str = const_format!(
	r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Sign in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card" aria-labelledby="auth-title">
			<h1 id="auth-title">Sign in</h1>
			<p class="auth-description" id="login-status">Sign in to your account on this server.</p>
			<noscript><p class="err">This page needs JavaScript.</p></noscript>
			<p class="err" id="login-error" role="alert" hidden></p>
			<div id="login-options">{{options}}</div>
		</main>
		<script src="/_matrix/static/client/login/login.js"></script>
	</body>
</html>"#
);

static PASSWORD_FORM: &str = r#"<form class="auth-form" id="login-form" method="POST">
				<label for="login-user">Username</label>
				<input id="login-user" type="text" autocomplete="username" autocapitalize="none" autofocus required>
				<label for="login-password">Password</label>
				<input id="login-password" type="password" autocomplete="current-password" required>
				<button type="submit">Sign in</button>
			</form>"#;

static NO_OPTIONS: &str =
	r#"<p class="err">This server offers no way to sign in on this page.</p>"#;

const LOGIN_JS: &str = include_str!("fallback.js");

/// # `GET /_matrix/static/client/login/`
///
/// Shows a page that signs the user in and hands the answer to the client.
///
/// It offers what `GET /login` lists: the password form and the identity
/// providers. The page's script calls `window.matrixLogin.onLogin` with the
/// answer of `POST /login`.
#[tracing::instrument(name = "login_fallback", level = "debug", skip_all)]
pub(crate) async fn login_fallback_route(
	State(services): State<crate::State>,
) -> impl IntoResponse {
	let options: String = login_types(&services)
		.filter_map(option)
		.collect();
	let options = if options.is_empty() { NO_OPTIONS } else { &options };
	let html = LOGIN_HTML.replace("{options}", options);
	let headers = [
		(CACHE_CONTROL, HeaderValue::from_static("no-store")),
		(REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
		(CONTENT_SECURITY_POLICY, HeaderValue::from_static(POLICY)),
	];

	(headers, Html(html))
}

pub(crate) async fn login_fallback_js_route() -> impl IntoResponse {
	let content_type = (CONTENT_TYPE, "application/javascript; charset=utf-8");
	let cache_control = (CACHE_CONTROL, "no-cache");

	([content_type, cache_control], LOGIN_JS)
}

fn option(login_type: LoginType) -> Option<Cow<'static, str>> {
	match login_type {
		| LoginType::Password(_) => Some(PASSWORD_FORM.into()),
		| LoginType::Sso(sso) => Some(sso_options(&sso).into()),
		| _ => None,
	}
}

/// Links to each provider listed, or to the server's own choice of one.
///
/// The script adds the address to return to.
fn sso_options(SsoLoginType { identity_providers, .. }: &SsoLoginType) -> String {
	let unlisted = identity_providers
		.is_empty()
		.then_some((Cow::Borrowed(REDIRECT), "Single sign-on"));

	let links = identity_providers
		.iter()
		.map(|provider| {
			let address = format!("{REDIRECT}/{}", url_encode(&provider.id));

			(address.into(), provider.name.as_str())
		})
		.chain(unlisted);

	provider_links("Continue with", links)
}
