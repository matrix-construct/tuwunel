use futures::future::ready;
use ruma::{device_id, user_id};
use tracing::Level;
use tuwunel_core::{config::Figment, debug::logging, utils::time::now_secs};

use super::*;
use crate::{
	Services,
	test_utils::{Fixture, Logs, fixture, released_after},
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

/// A refresh token stored as issued is exchanged, honored on a retry, and
/// revoked.
///
/// An early version of the importer stored them so, without our own prefix.
#[tokio::test]
async fn a_refresh_token_stored_as_issued_is_recognized() -> Result {
	let Some(fixture) = fixture_with_grace(3600).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let issued = "syr_issued";

	open_imported_session(&fixture.services, user, device, issued).await?;

	let refreshed = async || {
		let (access, _) = users.generate_access_token(false);
		let seen = users.classify_refresh_token(issued).await;

		users
			.rotate_refresh_token(&seen, issued, (&access, None), ready(Ok(())))
			.await
	};

	let successor = refreshed().await?;

	assert_eq!(refreshed().await?, successor, "a retry keeps the successor");

	users.revoke_session(issued).await?;

	assert!(!users.device_exists(user, device).await, "revoking it ends the session");

	for token in [issued, &successor] {
		let seen = users.classify_refresh_token(token).await;

		assert!(matches!(seen, RefreshToken::Unknown), "{token} outlived its session");
	}

	Ok(())
}

#[tokio::test]
async fn an_imported_spent_token_stays_in_grace() -> Result {
	spent_in_the_future(15, true).await
}

#[tokio::test]
async fn an_imported_spent_token_has_no_grace_when_disabled() -> Result {
	spent_in_the_future(0, false).await
}

/// Classifies a spent token an importer stamped with a time still to come.
///
/// Synapse accepts such a token until its successor is used, however long that
/// takes, so the importer picks a time the grace window never passes.
async fn spent_in_the_future(reuse_grace: u64, in_grace: bool) -> Result {
	let Some(fixture) = fixture_with_grace(reuse_grace).await? else {
		return Ok(());
	};

	let db = &fixture.services.db;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let (spent, successor) = ("refresh_syr_spent", "refresh_syr_successor");
	let in_a_month = now_secs().saturating_add(60 * 60 * 24 * 30);

	open_imported_session(&fixture.services, user, device, successor).await?;
	db["userdeviceid_spentrefresh"].put_raw((user, device), spent);

	for spent_at in [in_a_month, u64::MAX] {
		db["spentrefresh_userdeviceid"].raw_put(spent, (user, device, successor, spent_at));

		let seen = fixture
			.services
			.users
			.classify_refresh_token("syr_spent")
			.await;

		assert!(
			matches!(&seen, RefreshToken::Replayed { current, grace, .. }
				if current == successor && *grace == in_grace),
			"spent at {spent_at} with a grace of {reuse_grace} s"
		);
	}

	Ok(())
}

async fn fixture_with_grace(reuse_grace: u64) -> Result<Option<Fixture>> {
	fixture(Figment::new().join(("authentication.refresh_token.reuse_grace", reuse_grace))).await
}

/// Opens a session whose current refresh token is stored under the given key.
///
/// Its two rows are written directly, since the service stores no refresh token
/// but its own.
async fn open_imported_session(
	services: &Services,
	user: &UserId,
	device: &DeviceId,
	key: &str,
) -> Result {
	let (access, expires_in) = services.users.generate_access_token(true);
	let new_device = NewDevice {
		device_id: Some(device),
		access_token: Some(&access),
		expires_in,
		..Default::default()
	};

	services.users.create(user, None, None).await?;
	services
		.users
		.create_device(user, new_device)
		.await?;

	services.db["token_userdeviceid"].raw_put(key, (user, device, None::<u64>));
	services.db["userdeviceid_refresh"].put_raw((user, device), key);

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

/// A device seen again at its recorded address within the interval is not
/// recorded again.
///
/// A new address is recorded at once. A recorded time ahead of the clock is
/// replaced.
#[tokio::test]
async fn a_repeat_sighting_is_recorded_once_a_minute() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@member:localhost");
	let device = device_id!("DEVICE");
	let (same, new) = (IpAddr::from([192, 0, 2, 1]), IpAddr::from([192, 0, 2, 2]));
	let now = u64::from(MilliSecondsSinceUnixEpoch::now().get());
	let window = now..now.saturating_add(60_000);
	let ago = |secs: u64| Some(now.saturating_sub(secs.saturating_mul(1000)));
	let ahead = Some(now.saturating_add(3_600_000));

	open_refreshable_session(users, user, device).await?;
	users
		.rename_device(user, device, "Kitchen")
		.await?;

	for (stored, ip, should_record) in [
		(ago(30), Some(same), false),
		(ago(30), None, false),
		(ago(30), Some(new), true),
		(ago(120), Some(same), true),
		(None, Some(same), true),
		(ahead, Some(same), true),
	] {
		let last_seen_ts = stored
			.map(|ts| MilliSecondsSinceUnixEpoch(ts.try_into().expect("a time in milliseconds")));

		let last_seen_ip = Some(to_small_string(same));
		let seen_before = |device| (Device { last_seen_ip, last_seen_ts, ..device }, false);

		users
			.update_device_metadata(user, device, seen_before)
			.await?;

		users
			.update_device_last_seen(user, device, ip)
			.await?;

		let seen = users.get_device_metadata(user, device).await?;
		let case = format!("recorded at {stored:?}, seen at {ip:?}");
		let at = if should_record { ip.unwrap_or(same) } else { same };
		let ts = seen
			.last_seen_ts
			.map(|ts| u64::from(ts.get()))
			.expect("a last-seen time");

		assert_eq!(seen.last_seen_ip, Some(to_small_string(at)), "{case}: the address");
		assert_eq!(seen.display_name.as_deref(), Some("Kitchen"), "{case}: the name kept");

		match should_record {
			| true => assert!(window.contains(&ts), "{case}: recorded now"),
			| false => assert_eq!(Some(ts), stored, "{case}: not recorded"),
		}
	}

	Ok(())
}

#[test]
fn only_imported_refresh_tokens_are_stored_under_another_key() {
	for imported in ["syr_a", "mcr_a", "mar_a"] {
		assert_eq!(refresh_token_key(imported), format!("refresh_{imported}"));
	}

	for own in ["", "a", "refresh_a", "refresh_syr_a", "syt_a", "mct_a", "mat_a"] {
		assert_eq!(refresh_token_key(own), own);
	}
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
