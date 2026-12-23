use axum::extract::State;
use ruma::api::client::account::request_registration_token_via_email::{self, v3::Response};
use tuwunel_core::{Err, Result};
use tuwunel_service::threepid::canonicalize_email;

use super::email_token::send_email_token;
use crate::{
	Ruma,
	utils::{check_email_domain, check_registration_open},
};

/// # `POST /_matrix/client/v3/register/email/requestToken`
///
/// Request a validation token to verify an email address during registration.
///
/// A caller to whom registration is closed is refused before the address is
/// read, with the error `POST /register` gives.
pub(crate) async fn request_registration_token_via_email_route(
	State(services): State<crate::State>,
	body: Ruma<request_registration_token_via_email::v3::Request>,
) -> Result<Response> {
	if !services.sendmail.is_enabled() {
		return Err!(Request(ThreepidDenied("Email verification is not configured")));
	}

	check_registration_open(&services, body.appservice_info.as_ref())?;

	let email_canon = canonicalize_email(&body.email)?;

	check_email_domain(&services, &email_canon)?;

	if services
		.threepid
		.address_in_use(&email_canon)
		.await
	{
		return Err!(Request(ThreepidInUse("That email address is already in use")));
	}

	let sid = send_email_token(
		&services,
		body.rate_limit_ip,
		body.client_secret.as_str(),
		&email_canon,
		body.send_attempt.into(),
	)
	.await?;

	Ok(Response::new(sid))
}
