use std::net::IpAddr;

use futures::{FutureExt, TryFutureExt};
use ruma::{
	IdParseError, OwnedUserId, UserId,
	api::client::{
		session::login::v3::{Password, Request},
		uiaa,
	},
};
use tuwunel_core::{Err, Result, debug_warn, err};
use tuwunel_service::{Services, login_ratelimit::Reservation, users::lowercase_localpart};

use super::ldap_login;
use crate::Ruma;

pub(super) async fn handle_login(
	services: &Services,
	body: &Ruma<Request>,
	info: &Password,
	client: IpAddr,
) -> Result<OwnedUserId> {
	#[expect(deprecated)]
	let Password { identifier, password, user, .. } = info;

	let invalid = |error: IdParseError| {
		debug_warn!(%error, "Username is invalid");
		err!(Request(InvalidUsername("Username is invalid: {error}")))
	};

	let user_id = if let Some(uiaa::UserIdentifier::Matrix(uiaa::MatrixUserIdentifier {
		user: user_id,
		..
	})) = identifier
	{
		UserId::parse_with_server_name(user_id, &services.config.server_name)
	} else if let Some(user) = user {
		UserId::parse_with_server_name(user, &services.config.server_name)
	} else {
		return Err!(Request(Unknown(debug_warn!(
			?body.login_info,
			"Valid identifier or username was not provided (invalid or unsupported login type?)"
		))));
	}
	.map_err(invalid)?;

	if !services.globals.user_is_local(&user_id) {
		return Err!(Request(Unknown("User ID does not belong to this homeserver")));
	}

	let lowercased_user_id = lowercase_localpart(&user_id).map_err(invalid)?;

	if cfg!(feature = "ldap") && services.config.ldap.enable {
		ldap_login(services, &user_id, &lowercased_user_id, password, client)
			.boxed() // cold arm
			.await
	} else {
		password_login(services, &user_id, password, client).await
	}
}

/// Authenticates the given user by its ID and its password.
///
/// Returns the user ID if successful. A wrong password, a name matching no
/// account and an account that cannot sign in by password all get one error.
#[tracing::instrument(skip_all, fields(%user_id), name = "password")]
async fn password_login(
	services: &Services,
	user_id: &UserId,
	password: &str,
	client: IpAddr,
) -> Result<OwnedUserId> {
	services
		.users
		.password_login(user_id, password, client)
		.map_ok(signed_in)
		.await
}

/// Authenticates the given user by its password under a reservation taken
/// before the password was known to be local.
///
/// Returns the user ID if successful, refusing as `password_login` does.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
	name = "password",
)]
pub(super) async fn password_login_reserved(
	services: &Services,
	user_id: &UserId,
	password: &str,
	reservation: Reservation,
) -> Result<OwnedUserId> {
	services
		.users
		.password_login_reserved(user_id, password, reservation)
		.map_ok(signed_in)
		.await
}

/// The account a verified password signed in to, without its hash.
fn signed_in((user_id, _hash): (OwnedUserId, String)) -> OwnedUserId { user_id }
