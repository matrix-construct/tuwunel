use std::time::Duration;

use serde_json::{Value, from_str};
use tuwunel_core::{Result, err, ruma::thirdparty::Medium};

use super::{
	Reset,
	http::reset_password,
	scenarios::{A_EMAIL, Phase, assert_password, create_devices},
};

const LOCKED_PASSWORD: &str = "email-reset-a-locked-password";
const LOCKED_TOKENS: [&str; 1] = ["email-reset-user-a-locked-token-one-0005"];
const UNLOCKED_PASSWORD: &str = "email-reset-a-unlocked-password";

/// A locked account keeps its password and its sessions.
///
/// The holder of its mailbox is told of the lock, since the proof held. Once
/// the lock is lifted a new proof resets the password.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn refuse_while_locked(
	phase @ Phase { services, user_a, .. }: Phase<'_>,
) -> Result {
	let users = &services.users;

	create_devices(services, user_a, &LOCKED_TOKENS).await?;

	let password_hash = users.password_hash(user_a).await?;
	let session = users.find_from_token(LOCKED_TOKENS[0]).await?;

	users.set_locked(user_a, phase.user_b);

	let (status, body) =
		reset_with_proof(phase, "email-reset-locked-secret", LOCKED_PASSWORD).await?;

	let answer = from_str::<Value>(&body)?;

	assert_eq!(status, 401, "locked account password reset: {body}");
	assert_eq!(answer["errcode"], "M_USER_LOCKED", "{body}");
	assert_eq!(answer["soft_logout"], true, "{body}");
	assert_eq!(users.password_hash(user_a).await?, password_hash);

	assert_eq!(users.find_from_token(LOCKED_TOKENS[0]).await?, session);
	assert!(users.device_exists(user_a, &session.1).await, "a refused reset ended a session");

	users.clear_locked(user_a);

	let (status, body) =
		reset_with_proof(phase, "email-reset-unlocked-secret", UNLOCKED_PASSWORD).await?;

	assert_eq!(status, 200, "unlocked account password reset: {body}");

	let matches = true;

	assert_password(services, user_a, UNLOCKED_PASSWORD, matches).await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn reset_with_proof(
	phase: Phase<'_>,
	client_secret: &str,
	new_password: &str,
) -> Result<(u16, String)> {
	let threepid = &phase.services.threepid;
	let expires = Duration::from_mins(5);
	let pending = threepid
		.create_or_reuse_pending(client_secret, Medium::Email, A_EMAIL, 1, expires)
		.await?;

	let token = pending
		.token_to_send
		.as_deref()
		.ok_or_else(|| err!("password-reset proof did not mint a token"))?;

	threepid
		.validate_pending_token(&pending.sid, client_secret, token)
		.await?;

	let reset = Reset {
		sid: &pending.sid,
		client_secret,
		new_password,
		logout_devices: Some(true),
		substitution: phase.substitution,
	};

	reset_password(phase.client, phase.base, reset).await
}
