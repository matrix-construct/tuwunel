use std::time::Duration;

use axum::extract::State;
use ruma::api::client::session::{
	get_login_token,
	login::v3::{Request, Token},
};
use tuwunel_core::{Err, Result, utils::random_string};
use tuwunel_service::{
	Services,
	users::{LoginToken, LoginTokenPurpose},
};

use super::TOKEN_LENGTH;
use crate::{ClientIp, Ruma, router::auth_uiaa};

pub(super) async fn handle_login(
	services: &Services,
	_body: &Ruma<Request>,
	info: &Token,
) -> Result<LoginToken> {
	let Token { token } = info;

	if !services.config.authentication.login.via_token {
		return Err!(Request(Unknown("Token login is not enabled.")));
	}

	services
		.users
		.find_login_token_with_provider(token, LoginTokenPurpose::Login)
		.await
}

/// # `POST /_matrix/client/v1/login/get_token`
///
/// Allows a logged-in user to get a short-lived token which can be used
/// to log in with the m.login.token flow.
///
/// <https://spec.matrix.org/v1.13/client-server-api/#post_matrixclientv1loginget_token>
#[tracing::instrument(skip_all, fields(%client), name = "login_token")]
pub(crate) async fn login_token_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<get_login_token::v1::Request>,
) -> Result<get_login_token::v1::Response> {
	if !services
		.config
		.authentication
		.login
		.via_existing_session
		|| !services.config.authentication.login.via_token
	{
		return Err!(Request(Forbidden("Login via an existing session is not enabled")));
	}

	let sender_user = auth_uiaa(&services, &body).await?;
	if !services.users.is_active_local(&sender_user).await {
		return Err!(Request(UserDeactivated("This user has been deactivated.")));
	}

	let login_token = random_string(TOKEN_LENGTH);
	let expires_in =
		services
			.users
			.create_login_token(&sender_user, &login_token, LoginTokenPurpose::Login);

	Ok(get_login_token::v1::Response {
		expires_in: Duration::from_millis(expires_in),
		login_token,
	})
}
