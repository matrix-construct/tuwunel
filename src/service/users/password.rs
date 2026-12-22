use std::{borrow::Cow, net::IpAddr};

use futures::TryFutureExt;
use ruma::{IdParseError, OwnedUserId, UserId};
use tuwunel_core::{
	Result, debug_error, err, error, implement,
	utils::{
		hash::{
			is_bcrypt_hash, is_only_bcrypt_match, password as hash_password,
			verify_bcrypt_password, verify_password,
		},
		result::NotFound,
	},
	warn,
};

use super::is_password_hash;

#[cfg(test)]
mod tests;

/// Checks a password sign-in to a local account.
///
/// Tries the account `user_id` names, then the one its lowercased localpart
/// names. No such account, a wrong password, an account with no password to
/// check and one that signs in through a provider all get the same refusal,
/// and each keeps the failed-attempt token. Returns the account and the hash
/// its password verified against, or the one that replaced it.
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
		.verify_and_upgrade_password(&user_id, password, &hash)
		.await
		.inspect_err(|error| debug_error!(%error, "Password verification failed"))
		.map_err(|_| invalid())?;

	self.services
		.login_ratelimit
		.record_login(reservation)?;

	Ok((user_id, hash))
}

/// Verifies a plaintext password against the account's stored hash.
///
/// A bcrypt hash, imported from Synapse, is replaced with an Argon2id hash once
/// it verifies, unless other passwords could match it too. Returns the
/// replacement, or else the given hash, for binding a browser session to.
#[implement(super::Service)]
pub(crate) async fn verify_and_upgrade_password(
	&self,
	user_id: &UserId,
	password: &str,
	hash: &str,
) -> Result<String> {
	if !is_bcrypt_hash(hash) {
		return verify_password(password, hash).map(|()| hash.to_owned());
	}

	let plaintext = password.to_owned();
	let imported = hash.to_owned();
	let pepper = self
		.services
		.config
		.authentication
		.imported_bcrypt_pepper
		.clone()
		.unwrap_or_default();

	let replaceable = is_only_bcrypt_match(password, &pepper);
	let permit = self
		.checking_imported_password
		.clone()
		.acquire_owned()
		.await
		.map_err(|e| err!("{e}"))?;

	// At Synapse's default cost this would stall an async worker.
	self.services
		.server
		.runtime()
		.spawn_blocking(move || {
			// Held by the check itself, which outlives a dropped request.
			let _permit = permit;

			verify_bcrypt_password(&plaintext, &pepper, &imported)
		})
		.await??;

	if !replaceable {
		return Ok(hash.to_owned());
	}

	Ok(self
		.upgrade_imported_hash(user_id, password, hash)
		.await)
}

#[implement(super::Service)]
async fn upgrade_imported_hash(
	&self,
	user_id: &UserId,
	password: &str,
	verified_hash: &str,
) -> String {
	let _password_guard = self.changing_password.lock(user_id).await;

	// A password changed since the check must not be overwritten with the old one.
	if !self
		.password_hash(user_id)
		.await
		.is_ok_and(|current| current == verified_hash)
	{
		return verified_hash.to_owned();
	}

	match hash_password(password, self.services.config.password_hash_cost()) {
		| Ok(hash) => {
			self.db.userid_password.insert(user_id, &hash);
			hash.to_string()
		},
		| Err(e) => {
			warn!(%user_id, "Keeping the imported hash; re-hashing failed: {e}");
			verified_hash.to_owned()
		},
	}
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
