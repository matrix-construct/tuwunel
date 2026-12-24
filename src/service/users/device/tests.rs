use futures::future::ready;
use ruma::{device_id, user_id};
use tracing::Level;
use tuwunel_core::{config::Figment, debug::logging};

use super::*;
use crate::{
	test_utils::{Logs, fixture, released_after},
	users::Service,
};

const REFUSED: &str = "Refresh token refused.";

#[tokio::test]
async fn expired_refresh_grant_is_logged_with_its_device() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let refresh = open_refreshable_session(users, user, device).await?;
	let (access, _) = users.generate_access_token(false);

	fixture.services.db["token_userdeviceid"]
		.raw_put(refresh.as_str(), (user, device, Some(1_u64)));

	let logs = Logs::capture(&[Level::INFO, Level::WARN]);
	let seen = users.classify_refresh_token(&refresh).await;

	users
		.rotate_refresh_token(&seen, &refresh, (&access, None), ready(Ok(())))
		.await
		.expect_err("an expired refresh token is refused");

	let expired = [
		("message", "Refresh token expired."),
		("user_id", user.as_str()),
		("device_id", device.as_str()),
	];

	assert_eq!(logs.logged(Level::INFO, &expired), 1);
	assert_eq!(logs.logged(Level::WARN, &[("message", REFUSED)]), 0);

	Ok(())
}

#[tokio::test]
async fn refused_refresh_grant_names_its_device() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let refresh = open_refreshable_session(users, user, device).await?;
	let (access, _) = users.generate_access_token(false);
	let locked = ready(Err!(Request(Forbidden("The account is locked."))));
	let logs = Logs::capture(&[Level::WARN]);
	let seen = users.classify_refresh_token(&refresh).await;

	users
		.rotate_refresh_token(&seen, &refresh, (&access, None), locked)
		.await
		.expect_err("a refused account check refuses the token");

	let refused =
		[("message", REFUSED), ("user_id", user.as_str()), ("device_id", device.as_str())];

	// `debug_warn!` compiles out of builds without extra debug logging.
	assert_eq!(logs.logged(Level::WARN, &refused), usize::from(logging()));

	Ok(())
}

/// A waiting refresh returns the successor stored by the refresh ahead of it.
///
/// Acting on what it read before the wait, it would replace that successor, and
/// the client holding it would later be refused for reuse.
#[tokio::test]
async fn refresh_behind_another_keeps_its_successor() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let presented = open_refreshable_session(users, user, device).await?;
	let successor = generate_refresh_token();
	let (first, _) = users.generate_access_token(false);
	let (second, _) = users.generate_access_token(false);
	let seen = users.classify_refresh_token(&presented).await;
	let lock = users.lock_device(user, device).await;
	let ahead = async {
		users
			.issue_tokens(&lock, user, device, (&first, None), Some(&successor))
			.await
			.expect("the refresh ahead stores its tokens");

		drop(lock);
	};

	let behind = users.rotate_refresh_token(&seen, &presented, (&second, None), ready(Ok(())));

	let kept = released_after((), ahead, behind).await?;

	assert_eq!(kept, successor);

	Ok(())
}

#[tokio::test]
async fn a_raised_idle_lifetime_reaches_the_stored_token() -> Result {
	let config = Figment::new().join(("authentication.refresh_token.ttl", 2));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let access_token_ttl = fixture
		.services
		.config
		.authentication
		.access_token_ttl;

	let outlived = timepoint_from_now(Duration::from_secs(access_token_ttl))?;
	let refresh =
		open_refreshable_session(users, user_id!("@member:localhost"), device_id!("DEVICE"))
			.await?;

	let (.., expires_at) = users.find_from_token(&refresh).await?;

	assert!(expires_at.is_some_and(|deadline| deadline > outlived));

	Ok(())
}

#[test]
fn unrecognized_refresh_token_is_logged() {
	let logs = Logs::capture(&[Level::WARN]);
	let refusal = RefreshToken::Unknown
		.recognized_owner()
		.expect_err("an unrecognized token has no owner");

	let refused = [("message", "Refresh token is unrecognized.")];

	assert_eq!(refusal.sanitized_message(), "M_UNKNOWN_TOKEN: Refresh token is unrecognized.");
	assert_eq!(logs.logged(Level::WARN, &refused), usize::from(logging()));
}

#[tokio::test]
async fn access_lookup_only_returns_access_tokens() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let (access, _) = users.generate_access_token(false);
	let refresh = generate_refresh_token();

	for token in [&access, &refresh] {
		fixture.services.db["token_userdeviceid"]
			.raw_put(token.as_str(), (user, device, None::<u64>));
	}

	assert_eq!(users.find_from_access_token(&access).await?.0, user);

	assert!(
		users
			.find_from_access_token(&refresh)
			.await
			.is_not_found()
	);

	assert!(
		users
			.find_from_unexpired_token(&refresh)
			.await
			.is_none()
	);

	assert_eq!(users.find_from_token(&refresh).await?.0, user);

	Ok(())
}

#[test]
fn absent_device_id_is_generated() {
	let device_id = resolve_device_id(None);

	assert_eq!(device_id.as_str().len(), DEVICE_ID_LENGTH);
}

#[test]
fn empty_device_id_is_generated() {
	let device_id = resolve_device_id(Some("".into()));

	assert_eq!(device_id.as_str().len(), DEVICE_ID_LENGTH);
}

#[test]
fn provided_device_id_is_preserved() {
	let device_id = resolve_device_id(Some("HELLOWORLD".into()));

	assert_eq!(device_id.as_str(), "HELLOWORLD");
}

/// Opens a session on a new device of a new user, returning its refresh
/// token.
///
/// The token classifies as current until a test rewrites its row.
async fn open_refreshable_session(
	users: &Service,
	user: &UserId,
	device: &DeviceId,
) -> Result<String> {
	let (access, expires_in) = users.generate_access_token(true);
	let refresh = generate_refresh_token();
	let new_device = NewDevice {
		device_id: Some(device),
		access_token: Some(&access),
		expires_in,
		refresh_token: Some(&refresh),
		..Default::default()
	};

	users.create(user, None, None).await?;
	users.create_device(user, new_device).await?;

	Ok(refresh)
}
