use std::{borrow::Cow, net::IpAddr};

use futures::TryFutureExt;
use ruma::{IdParseError, OwnedUserId, UserId};
use tuwunel_core::{
	Result, debug_error, err, error, implement,
	utils::{hash::verify_password, result::NotFound},
};

use super::is_password_hash;
use crate::login_ratelimit::Reservation;

/// Checks a password sign-in to a local account.
///
/// Tries the account `user_id` names, then the one its lowercased localpart
/// names. No such account, a wrong password, an account with no password to
/// check and one that signs in through a provider all get the same refusal,
/// and each keeps the failed-attempt token. Returns the account and the hash
/// its password verified against.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all, fields(%user_id))]
pub async fn password_login(
	&self,
	user_id: &UserId,
	password: &str,
	client: IpAddr,
) -> Result<(OwnedUserId, String)> {
	// Before any account lookup, so a refusal reads alike for real and unknown accounts.
	let reservation = self
		.services
		.login_ratelimit
		.reserve_login_attempt(user_id, client)?;

	self.password_login_reserved(user_id, password, reservation)
		.await
}

/// Checks a password sign-in under a reservation the caller has taken.
///
/// An attempt that reserved before it knew its password was local is charged
/// once. Otherwise as `password_login`.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	),
)]
pub async fn password_login_reserved(
	&self,
	user_id: &UserId,
	password: &str,
	reservation: Reservation,
) -> Result<(OwnedUserId, String)> {
	let invalid = || err!(Request(Forbidden("Invalid username or password.")));
	let lowercased = async |error| -> Result<_> {
		let lowercased = lowercase_localpart(user_id)?;

		if *lowercased == *user_id {
			return Err(error);
		}

		let hash = self.password_hash(&lowercased).await?;

		Ok((lowercased.into_owned(), hash))
	};

	let (user_id, hash) = self
		.password_hash(user_id)
		.map_ok(|hash| (user_id.to_owned(), hash))
		.or_else(lowercased)
		.map_err(|_| invalid())
		.await?;

	// Other origins sign in through their provider; a legacy account has none.
	let checkable = is_password_hash(&hash)
		&& self
			.origin(&user_id)
			.await
			.present()
			.inspect_err(
				|error| error!(%user_id, %error, "Refusing a password sign-in on an unreadable origin"),
			)
			.is_ok_and(|origin| origin.is_none_or(|origin| origin == "password"));

	if !checkable {
		return Err(invalid());
	}

	verify_password(password, &hash)
		.inspect_err(|error| debug_error!(%error, "Password verification failed"))
		.map_err(|_| invalid())?;

	self.services
		.login_ratelimit
		.record_login(reservation)?;

	Ok((user_id, hash))
}

/// Lowercases a user ID's localpart, keeping its server name.
///
/// Builds the ID whole, since a historical localpart may itself start with `@`
/// and would read as a whole ID on its own. Borrows the ID when its localpart
/// is lowercase ASCII already.
pub fn lowercase_localpart(user_id: &UserId) -> Result<Cow<'_, UserId>, IdParseError> {
	let localpart = user_id.localpart();

	if localpart
		.bytes()
		.all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
	{
		return Ok(Cow::Borrowed(user_id));
	}

	let localpart = localpart.to_lowercase();

	OwnedUserId::from_parts('@', &localpart, user_id.server_name().as_str().into())
		.map(Cow::Owned)
}
