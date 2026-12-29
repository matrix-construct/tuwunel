use std::{borrow::Cow, net::IpAddr};

use futures::TryFutureExt;
use ruma::{IdParseError, OwnedUserId, UserId};
use tuwunel_core::{
	Err, Result, debug_error, defer, err, error, implement,
	smallstr::SmallString,
	utils::{
		hash::{
			can_upgrade_bcrypt_password, is_bcrypt_hash, is_keyed_argon2_hash,
			password as hash_password, verify_bcrypt_password, verify_keyed_password,
			verify_password,
		},
		result::NotFound,
	},
	warn,
};

use super::{PASSWORD_SENTINEL, is_password_hash, refuse_sentinel};
use crate::login_ratelimit::Reservation;

type Secret = SmallString<[u8; 32]>;

#[cfg(test)]
mod tests;

/// Checks a password sign-in to a local account.
///
/// Tries the account `user_id` names, then the one its lowercased localpart
/// names. No such account, a wrong password, an account with no password to
/// check and one that signs in through a provider all get the same refusal,
/// and each keeps the failed-attempt token. Returns the account and the hash
/// its password verified against, or the Argon2id hash that replaced an
/// imported one.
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

	let hash = self
		.verify_and_upgrade_password(&user_id, password, hash)
		.inspect_err(|error| debug_error!(%error, "Password verification failed"))
		.map_err(|_| invalid())
		.await?;

	self.services
		.login_ratelimit
		.record_login(reservation)?;

	Ok((user_id, hash))
}

/// Refuses a password that a person may not choose.
///
/// Such a password has fewer characters than `password_min_length`, or is the
/// reserved sentinel. A route asks before it spends a registration token or an
/// emailed proof. What an administrator or a bridge sets is not checked.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub fn check_chosen_password(&self, password: &str) -> Result {
	refuse_sentinel(Some(password))?;

	let min = self
		.services
		.config
		.authentication
		.password_min_length;

	if password.chars().take(min).count().lt(&min) {
		return Err!(Request(WeakPassword(
			"The password must be at least {min} characters long."
		)));
	}

	Ok(())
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

/// Verifies a plaintext password against the account's stored hash.
///
/// An imported hash, either bcrypt or Argon2 keyed with a secret, is replaced
/// with an unkeyed Argon2id hash once it verifies. It stays if the password is
/// the reserved sentinel, whose hash would read as the sentinel itself. A
/// bcrypt hash also stays if the password is not ASCII or reaches 72 bytes with
/// the pepper, since others would then match it too. Returns the hash the
/// password verified against, or the Argon2id hash written in its place; a
/// browser session binds to it.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all, fields(%user_id))]
pub(crate) async fn verify_and_upgrade_password(
	&self,
	user_id: &UserId,
	password: &str,
	hash: String,
) -> Result<String> {
	if is_keyed_argon2_hash(&hash) {
		let secret = self
			.services
			.config
			.authentication
			.imported_argon2_secret
			.as_deref()
			.unwrap_or_default();

		verify_keyed_password(password, &hash, secret.as_bytes())?;

		let hash = self
			.upgrade_imported_hash(user_id, password, hash)
			.await;

		return Ok(hash);
	}

	if !is_bcrypt_hash(&hash) {
		return verify_password(password, &hash).map(|()| hash);
	}

	let slots = self.checking_imported_password.clone();
	let Ok(permit) = slots.acquire_owned().await else {
		return Err!(debug_warn!("The imported password check semaphore is closed."));
	};

	let plaintext = Secret::from(password);
	let pepper: Secret = self
		.services
		.config
		.authentication
		.imported_bcrypt_pepper
		.as_deref()
		.map(Into::into)
		.unwrap_or_default();

	let replaceable = can_upgrade_bcrypt_password(password, &pepper);

	// At Synapse's default cost this would stall an async worker.
	let task = self
		.services
		.server
		.runtime()
		.spawn_blocking(move || {
			// Held by the check itself, which outlives a cancelled request.
			let _permit = permit;

			verify_bcrypt_password(&plaintext, &pepper, &hash).map(|()| hash)
		});

	// on cancellation, drop a check still queued for the blocking pool
	let abort = task.abort_handle();

	defer! {{ abort.abort(); }}

	let imported = task.await??;

	if !replaceable {
		return Ok(imported);
	}

	let hash = self
		.upgrade_imported_hash(user_id, password, imported)
		.await;

	Ok(hash)
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all, fields(%user_id))]
async fn upgrade_imported_hash(
	&self,
	user_id: &UserId,
	password: &str,
	verified_hash: String,
) -> String {
	// Kept as imported, since an Argon2id hash of the sentinel is repaired into it.
	if password == PASSWORD_SENTINEL {
		return verified_hash;
	}

	let _password_guard = self.changing_password.lock(user_id).await;

	// A password changed since the check must not be overwritten with the old one.
	if !self
		.password_hash(user_id)
		.await
		.is_ok_and(|current| current == verified_hash)
	{
		return verified_hash;
	}

	match hash_password(password, self.services.config.password_hash_cost()) {
		| Ok(hash) => {
			self.db.userid_password.insert(user_id, &hash);
			hash.into_string()
		},
		| Err(error) => {
			warn!(%user_id, %error, "Keeping the imported password hash; rehashing failed");
			verified_hash
		},
	}
}
