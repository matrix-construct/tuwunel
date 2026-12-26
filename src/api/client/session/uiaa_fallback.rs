//! Fallback pages for the stages of interactive authentication that a client
//! cannot display.
//!
//! A page performs its stage alone and never the client's request: the client
//! goes on with only the session. Whoever knows the ID of a registration's
//! session may open its pages, so they name neither the user nor the session's
//! other stages.

use std::{borrow::Cow, convert::identity};

use axum::{
	body::Body,
	extract::{Form, Path, RawQuery, State, rejection::FormRejection},
	response::{Html, IntoResponse, Response},
};
use const_str::{format as const_format, replace};
use futures::TryFutureExt;
use http::{
	StatusCode,
	header::{CACHE_CONTROL, REFERRER_POLICY},
};
use ruma::api::client::uiaa::{
	AuthData, AuthType, Dummy, RegistrationToken, Terms,
	get_uiaa_fallback_page::v3::{Request, Response as FallbackPage},
};
use serde::Deserialize;
use serde_html_form::from_str as from_form_str;
use tuwunel_core::{Result, err};
use tuwunel_service::{Services, uiaa::StageStatus};

use super::sso::sso_page;
use crate::{
	RateLimitIp, Ruma,
	router::{ACCOUNT_HEAD, TOKEN_FIELD, error_block, terms_block},
	utils::cross_signing_reset_url,
};

type Refusal = Cow<'static, str>;

type RateLimitAddress = Result<RateLimitIp, (StatusCode, &'static str)>;

#[derive(Deserialize)]
pub(crate) struct SessionQuery {
	session: String,
}

/// What the page of a registration's stage sends.
///
/// Each page has one of the fields or none, so the stage in the address decides
/// which one is read.
#[derive(Default, Deserialize)]
pub(crate) struct StageForm {
	accept_terms: Option<String>,
	registration_token: Option<String>,
}

/// # `GET /_matrix/client/v3/auth/{auth_type}/fallback/web`
///
/// Shows the page of one stage of interactive authentication.
///
/// The stages of a registration have a form each, single sign-on a button to
/// the provider, and a key reset leads to the account page. A stage already
/// completed gets the page that tells the client so.
#[tracing::instrument(
	name = "uiaa_fallback",
	level = "debug",
	skip_all,
	fields(
		auth_type = %body.body.auth_type,
	),
)]
pub(crate) async fn uiaa_fallback_route(
	State(services): State<crate::State>,
	body: Ruma<Request>,
) -> Result<FallbackPage, Response> {
	let Request { auth_type, session } = &body.body;

	// The answer of the Ruma type carries no headers, so pages take the other arm.
	Err(match auth_type {
		| AuthType::Sso => sso_page(&services, session).await,
		| AuthType::OAuth =>
			return cross_signing_reset_url(&services)
				.map(FallbackPage::redirect)
				.map_err(|_| no_page()),

		| AuthType::RegistrationToken | AuthType::Terms | AuthType::Dummy =>
			open_stage(&services, session, auth_type)
				.map_ok(|()| stage_form(&services, auth_type, None))
				.unwrap_or_else(identity)
				.await,

		| _ => no_page(),
	})
}

/// # `POST /_matrix/client/v3/auth/{auth_type}/fallback/web`
///
/// Performs a registration's stage from the form its page shows.
///
/// A refused form comes back with the reason. A stage that is done stays done,
/// so sending the form twice spends no second use of a token.
#[tracing::instrument(
	name = "uiaa_fallback",
	level = "debug",
	skip_all,
	fields(
		%auth_type,
	),
)]
pub(crate) async fn uiaa_fallback_submit_route(
	State(services): State<crate::State>,
	client: RateLimitAddress,
	Path(auth_type): Path<AuthType>,
	RawQuery(query): RawQuery,
	form: Result<Form<StageForm>, FormRejection>,
) -> Response {
	if !matches!(auth_type, AuthType::RegistrationToken | AuthType::Terms | AuthType::Dummy) {
		return no_page();
	}

	let Ok(SessionQuery { session }) = from_form_str(&query.unwrap_or_default()) else {
		return unavailable();
	};

	if let Err(page) = open_stage(&services, &session, &auth_type).await {
		return page;
	}

	let form = form.map(|Form(form)| form).unwrap_or_default();

	let again = |reason: &str| stage_form(&services, &auth_type, Some(reason));

	match perform(&services, client, &session, &auth_type, form).await {
		| Ok(None) => done(),
		| Ok(Some(reason)) => (StatusCode::FORBIDDEN, again(&reason)).into_response(),
		| Err(error) => {
			let page = again(&error.sanitized_message());

			(error.status_code(), error.retry_after_header(), page).into_response()
		},
	}
}

/// Checks that the stage is open, or returns the page to show instead.
///
/// The service judges the stage again before it performs it, so this decides the
/// page alone. Terms the operator has since removed cannot be shown, so nobody
/// can accept them here.
#[tracing::instrument(level = "debug", skip_all)]
async fn open_stage(
	services: &Services,
	session: &str,
	auth_type: &AuthType,
) -> Result<(), Response> {
	if *auth_type == AuthType::Terms && services.config.registration_terms.is_empty() {
		return Err(unavailable());
	}

	match services
		.uiaa
		.registration_stage(session, auth_type)
		.await
	{
		| StageStatus::Open => Ok(()),
		| StageStatus::Completed => Err(done()),
		| StageStatus::Unavailable => Err(unavailable()),
	}
}

/// Performs the stage, or returns why the form was refused.
///
/// A refusal is the user's to correct on the page, under a 403. An error keeps
/// its own status.
#[tracing::instrument(level = "debug", skip_all)]
async fn perform(
	services: &Services,
	client: RateLimitAddress,
	session: &str,
	auth_type: &AuthType,
	form: StageForm,
) -> Result<Option<Refusal>> {
	let own = || session.to_owned().into();
	let auth = match auth_type {
		| AuthType::Dummy => AuthData::Dummy(Dummy { session: own() }),
		| AuthType::Terms if form.accept_terms.as_deref() != Some("on") =>
			return Ok(Some("You must accept the terms to register.".into())),

		| AuthType::Terms => AuthData::Terms(Terms { session: own() }),
		| _ => {
			let RateLimitIp(client) = client.map_err(|(_, message)| err!("{message}"))?;

			// Before the token is read, as asking whether one is valid is limited.
			services
				.registration_tokens
				.check_validity_rate_limit(client)?;

			let token = form.registration_token.unwrap_or_default();

			AuthData::RegistrationToken(RegistrationToken { token, session: own() })
		},
	};

	services
		.uiaa
		.complete_registration_stage(session, &auth)
		.map_ok(|refusal| refusal.map(Refusal::Owned))
		.await
}

/// Renders the form of a stage, which goes to the page's own address.
///
/// `error` is why the last one sent was refused.
fn stage_form(services: &Services, stage: &AuthType, error: Option<&str>) -> Response {
	let (title, description, fields) = match stage {
		| AuthType::Terms => (
			"Accept the terms",
			"This server asks for your agreement before it registers an account.",
			terms_block(services.config.registration_terms.values()).into(),
		),
		| AuthType::RegistrationToken => (
			"Enter your token",
			"This server registers accounts with a token from its administrator.",
			Cow::Borrowed(TOKEN_FIELD),
		),
		| _ => ("Continue", "Continue to register your account.", Cow::default()),
	};

	let error = error_block(error);
	let html = format!(
		r#"<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>{title} · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card" aria-labelledby="auth-title">
			<h1 id="auth-title">{title}</h1>
			<p class="auth-description">{description}</p>
			{error}
			<form class="auth-form" method="POST">
				{fields}
				<button type="submit">Continue</button>
			</form>
		</main>
	</body>
</html>"#
	);

	respond(StatusCode::OK, html)
}

/// Tells the client that opened the page that its stage is completed.
///
/// The page's script calls `onAuthDone` or posts `authDone` to its opener.
pub(super) fn done() -> Response { respond(StatusCode::OK, include_str!("sso/complete.html")) }

/// Answers for a session or a stage that cannot be completed here.
///
/// One text for every reason keeps the page from telling which sessions exist.
pub(super) fn unavailable() -> Response { respond(StatusCode::NOT_FOUND, UNAVAILABLE_HTML) }

fn no_page() -> Response { respond(StatusCode::NOT_FOUND, NO_PAGE_HTML) }

/// Prevents caching and disclosure of the page's address through `Referer`.
///
/// Its address holds the session, and the terms are documents elsewhere.
pub(super) fn respond(status: StatusCode, html: impl Into<Body>) -> Response {
	let headers = [(CACHE_CONTROL, "no-store"), (REFERRER_POLICY, "no-referrer")];

	(status, headers, Html(html.into())).into_response()
}

static UNAVAILABLE_HTML: &str = replace!(
	MESSAGE_HTML,
	"{message}",
	"This step is not available. Go back to your app and try again."
);

static NO_PAGE_HTML: &str =
	replace!(MESSAGE_HTML, "{message}", "This step has no page here. Go back to your app.");

const MESSAGE_HTML: &str = const_format!(
	r#"<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Step not available · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card auth-complete" aria-labelledby="auth-title">
			<h1 id="auth-title">Step not available</h1>
			<p class="auth-description">{{message}}</p>
		</main>
	</body>
</html>"#
);
