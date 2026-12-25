use ruma::{ID_MAX_BYTES, UserId};
use tuwunel_core::{Err, Result, implement, utils::result::NotFound};

use super::{PASSWORD_DISABLED, refuse_sentinel};

/// Creates a new account on this homeserver.
///
/// The origin defaults to "password", a sign-in with the user ID and password;
/// accounts of other origins (such as "ldap" or "jwt") sign in their own way.
///
/// An existing account is refused with `M_USER_IN_USE`. The check runs under
/// the user's password lock with the writes, so of concurrent creations of one
/// user only the first succeeds.
#[implement(super::Service)]
#[inline]
#[tracing::instrument(level = "debug", skip(self, password))]
pub async fn create(
	&self,
	user_id: &UserId,
	password: Option<&str>,
	origin: Option<&str>,
) -> Result {
	let _password_guard = self.changing_password.lock(user_id).await;

	if self.account_exists(user_id).await? {
		return Err!(Request(UserInUse("User ID is not available.")));
	}

	self.create_locked(user_id, password, origin)
		.await
}

/// Creates the account unless one exists, which is left as it is.
///
/// For callers that need the account to exist rather than to be new: a remote
/// user first seen in a room or a profile, an appservice's sender, a JWT
/// sign-in. Of concurrent calls for one user, the first creates and the rest
/// find it.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, password))]
pub async fn create_if_absent(
	&self,
	user_id: &UserId,
	password: Option<&str>,
	origin: Option<&str>,
) -> Result {
	if self.account_exists(user_id).await? {
		return Ok(());
	}

	let _password_guard = self.changing_password.lock(user_id).await;

	if self.account_exists(user_id).await? {
		return Ok(());
	}

	self.create_locked(user_id, password, origin)
		.await
}

/// Reads whether the user has an account.
///
/// Unlike `exists`, a failed read is an error rather than absence, since the
/// callers create the account when it is absent.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn account_exists(&self, user_id: &UserId) -> Result<bool> {
	self.db
		.userid_password
		.get(user_id)
		.await
		.present()
		.map(|password| password.is_some())
}

/// Writes a new account's origin and password.
///
/// The caller holds the user's password lock and found no account under it. A
/// name once joined to the admin room is still refused, and so is the sentinel
/// as the password of a password-origin account. A user ID over the length
/// limit is refused with `M_INVALID_USERNAME` unless the account has no
/// password, as remote users and an appservice's sender have none.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, password))]
async fn create_locked(
	&self,
	user_id: &UserId,
	password: Option<&str>,
	origin: Option<&str>,
) -> Result {
	self.check_creation(user_id).await?;

	let origin = origin.unwrap_or("password");

	if origin == "password" {
		refuse_sentinel(password)?;
	}

	if password.is_none() {
		self.create_disabled(user_id, origin);
		return Ok(());
	}

	if user_id.as_bytes().len() > ID_MAX_BYTES {
		return Err!(Request(InvalidUsername("User ID is longer than {ID_MAX_BYTES} bytes.")));
	}

	self.db.userid_origin.insert(user_id, origin);
	self.set_password_locked(user_id, password).await
}

#[implement(super::Service)]
fn create_disabled(&self, user_id: &UserId, origin: &str) {
	let mut txn = self.services.db.txn();

	txn.insert_raw(&self.db.userid_origin, user_id, origin);
	txn.insert_raw(&self.db.userid_password, user_id, PASSWORD_DISABLED);
	txn.execute();
}

#[cfg(test)]
mod tests;
