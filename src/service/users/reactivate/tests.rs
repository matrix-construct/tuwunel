use ruma::user_id;
use tuwunel_core::{Result, config::Figment};

use crate::{test_utils::fixture, users::PASSWORD_SENTINEL};

/// Reactivation leaves an active account's password alone.
///
/// Only a deactivated account is given the no-password marker. It is active from
/// then on, so a repeated call finds nothing to do.
#[tokio::test]
async fn reactivation_spares_an_active_account() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user_id = user_id!("@reactivated:localhost");

	users
		.create(user_id, Some("test-password"), None)
		.await?;

	let hash = users.password_hash(user_id).await?;
	let active = users.reactivate_account(user_id).await?;
	let kept = users.password_hash(user_id).await?;

	users.set_password(user_id, None).await?;

	let deactivated = users.reactivate_account(user_id).await?;
	let stored = users.password_hash(user_id).await?;
	let repeated = users.reactivate_account(user_id).await?;

	assert!(!active, "an active account needs no reactivation");
	assert_eq!(kept, hash, "its password stays");
	assert!(deactivated, "a deactivated account is reactivated");
	assert_eq!(stored, PASSWORD_SENTINEL, "without a password");
	assert!(!repeated, "and is active afterwards");

	Ok(())
}
