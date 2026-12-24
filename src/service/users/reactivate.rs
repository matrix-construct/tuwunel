use std::pin::pin;

use futures::StreamExt;
use ruma::UserId;
use tuwunel_core::{Result, implement};

use super::PASSWORD_SENTINEL;

/// Reactivates an account without giving it a password.
///
/// Returns false, writing nothing, for an account that is already active. An
/// account created without a password also reads as deactivated and is activated;
/// [`Self::was_deactivated`] tells the two apart. Nothing else a deactivation
/// removed comes back, and an erasure mark stays.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn reactivate_account(&self, user_id: &UserId) -> Result<bool> {
	let _password_guard = self.changing_password.lock(user_id).await;

	if !self.is_deactivated(user_id).await? {
		return Ok(false);
	}

	self.set_password_locked(user_id, Some(PASSWORD_SENTINEL))
		.await?;

	Ok(true)
}

/// Whether the account was deactivated, rather than created without a password.
///
/// Both store an empty password, so this is inferred. The server user, an
/// appservice's sender and the users in its exclusive namespace are created
/// that way and never count. Any other account counts once it has no device: a
/// deactivation removes them all, and a guest without one cannot sign in again.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn was_deactivated(&self, user_id: &UserId) -> bool {
	user_id != self.services.globals.server_user
		&& self.is_guest(user_id).await
		&& pin!(self.all_device_ids(user_id))
			.next()
			.await
			.is_none()
}

#[cfg(test)]
mod tests;
