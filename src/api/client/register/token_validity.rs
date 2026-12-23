use axum::extract::State;
use ruma::api::client::account::check_registration_token_validity;
use tuwunel_core::{Err, Result};

use crate::{Ruma, utils::check_registration_open};

/// # `GET /_matrix/client/v1/register/m.login.registration_token/validity`
///
/// Checks whether a registration token is currently valid.
///
/// A caller to whom registration is closed is refused before the token is read,
/// with the error `POST /register` gives. The route has no rate limit.
pub(crate) async fn check_registration_token_validity(
	State(services): State<crate::State>,
	body: Ruma<check_registration_token_validity::v1::Request>,
) -> Result<check_registration_token_validity::v1::Response> {
	check_registration_open(&services, body.appservice_info.as_ref())?;

	if !services.registration_tokens.is_enabled().await {
		return Err!(Request(Forbidden("Server does not allow token registration")));
	}

	let valid = services
		.registration_tokens
		.is_token_valid(&body.token)
		.await
		.is_ok();

	Ok(check_registration_token_validity::v1::Response { valid })
}
