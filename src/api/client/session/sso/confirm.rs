//! The step between a finished sign-in and a client nobody vouched for.
//!
//! The user sees where the sign-in leads and continues by a form. Only then is
//! the login token made.

use axum::{
	extract::{Form, State, rejection::FormRejection},
	response::{IntoResponse, Response},
};
use http::{
	StatusCode,
	header::{HeaderValue, SET_COOKIE},
};
use ruma::UserId;
use serde::Deserialize;
use tuwunel_core::{Result, smallstr::SmallString, utils::random_string};
use tuwunel_service::{Services, users::LoginTokenPurpose};
use url::Url;

use super::{
	TOKEN_LENGTH, finalize_login_redirect, own_page,
	page::{confirmation, refusal, way_back},
	parse_redirect_url,
};
use crate::ClientIp;

type Ticket = SmallString<[u8; TOKEN_LENGTH]>;

/// What the confirmation page's form sends.
///
/// The ticket stands for the finished sign-in. The address is not tied to it:
/// whoever holds the ticket reads the answer anyway.
#[derive(Deserialize)]
pub(crate) struct Continue {
	ticket: Ticket,

	#[serde(rename = "redirectUrl")]
	redirect_url: String,
}

/// Asks the user to continue to an address nobody vouched for.
///
/// The page holds a ticket in place of the login token, which is made only when
/// the user continues. Time spent reading the page does not count against it.
pub(super) fn confirm_login_redirect(
	services: &Services,
	redirect_url: &Url,
	user_id: &UserId,
	cookie: &str,
	provider_id: &str,
) -> Result<Response> {
	let ticket = random_string(TOKEN_LENGTH);
	let _ticket_expires_in = services.users.create_login_token_with_provider(
		user_id,
		&ticket,
		Some(provider_id),
		LoginTokenPurpose::Confirm,
	);

	let cookie = HeaderValue::from_str(cookie)?;
	let page = confirmation(user_id, redirect_url, &ticket);

	let response = ([(SET_COOKIE, cookie)], page).into_response();

	Ok(response)
}

/// # `POST /_tuwunel/sso/callback/{idpId}`
///
/// Continues from the confirmation page to the client, with a login token made
/// at this moment.
///
/// The answer is a page that sends the browser on and carries a link, not a
/// redirect. Browsers apply every `form-action` policy, including those added by
/// proxies, to redirects after a form submission.
///
/// The ticket alone says who signs in, and nothing but the page shown to that
/// user holds it. An address that is one of this server's own pages is refused,
/// since a token for one of those can do more than sign in.
#[tracing::instrument(
	name = "sso_continue",
	level = "debug",
	skip_all,
	fields(
		%client,
	),
)]
pub(crate) async fn sso_continue_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	form: Result<Form<Continue>, FormRejection>,
) -> Response {
	let accepted = form.ok().and_then(|Form(form)| {
		let redirect_url = parse_redirect_url(&form.redirect_url).ok()?;

		own_page(&services, &redirect_url)
			.is_none()
			.then_some((form.ticket, redirect_url))
	});

	let Some((ticket, redirect_url)) = accepted else {
		let message = "This sign-in cannot return to the address it names.";

		return refusal(StatusCode::BAD_REQUEST, message);
	};

	let Ok(login) = services.users.release_login_ticket(&ticket).await else {
		let message = "This page has expired. Go back to your app and sign in again.";

		return refusal(StatusCode::FORBIDDEN, message);
	};

	let provider_id = login.idp_id.as_deref();
	let location = finalize_login_redirect(&services, redirect_url, &login.user_id, provider_id);

	way_back(&location)
}
