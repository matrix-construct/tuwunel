use std::net::IpAddr;

use futures::{FutureExt, TryFutureExt};
use ruma::{
	IdParseError, OwnedUserId, UserId,
	api::client::{
		session::login::v3::Password,
		uiaa::{EmailUserIdentifier, MatrixUserIdentifier, UserIdentifier},
	},
};
use tuwunel_core::{Err, Result, debug_warn, err, utils::BoolExt};
use tuwunel_service::{
	Services,
	login_ratelimit::Reservation,
	threepid::{canonicalize_email, is_third_party},
	users::lowercase_localpart,
};

use super::ldap_login;

pub(super) async fn handle_login(
	services: &Services,
	info: &Password,
	client: IpAddr,
) -> Result<OwnedUserId> {
	#[expect(deprecated)]
	let Password {
		identifier,
		password,
		user,
		address,
		medium,
	} = info;

	let invalid = |error: IdParseError| {
		debug_warn!(%error, "Username is invalid");
		err!(Request(InvalidUsername("Username is invalid: {error}")))
	};

	let local = |user: &str| {
		UserId::parse_with_server_name(user, &services.config.server_name).map_err(invalid)
	};

	// The oldest fields count only where neither newer one names the user.
	let legacy = medium.as_deref().zip(address.as_ref());
	let user_id = match (identifier, user, legacy) {
		| (Some(UserIdentifier::Email(EmailUserIdentifier { address, .. })), ..)
		| (None, None, Some(("email", address))) =>
			third_party_user(services, Some(address), client).await?,

		| (Some(UserIdentifier::Matrix(MatrixUserIdentifier { user, .. })), ..)
		| (_, Some(user), _) => local(user)?,
		| (None, None, Some(_)) => third_party_user(services, None, client).await?,
		| (Some(id), ..) if is_third_party(id) =>
			third_party_user(services, None, client).await?,
		| _ =>
			return Err!(Request(Unknown(
				"Valid identifier or username was not provided (invalid or unsupported login \
				 type?)"
			))),
	};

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

/// Resolves an email address to its account.
///
/// One that leads to no account counts against the same limits and returns the
/// same error as a wrong password, so neither tells which addresses are bound. A
/// phone number or an identifier of another kind comes without an address.
#[tracing::instrument(level = "debug", skip_all)]
async fn third_party_user(
	services: &Services,
	address: Option<&str>,
	client: IpAddr,
) -> Result<OwnedUserId> {
	let email = address
		.and_then(|address| canonicalize_email(address).ok())
		.unwrap_or_default();

	let bound = email
		.is_empty()
		.is_false()
		.then_async(|| services.threepid.user_id_for_email(&email))
		.map(Option::transpose)
		.map_ok(Option::flatten)
		.await?;

	if let Some(user_id) = bound {
		return Ok(user_id);
	}

	services
		.login_ratelimit
		.count_unknown_login(&email, client)?;

	Err!(Request(Forbidden("Invalid username or password.")))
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
