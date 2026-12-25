use std::{
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Wake, Waker},
};

use futures::{future::join, pin_mut};
use ruma::{OwnedUserId, UserId, api::error::ErrorKind, user_id};
use tuwunel_core::{Result, config::Figment, utils::hash::verify_password};
use tuwunel_database::Engine;

use crate::{
	Services,
	test_utils::{fixture, poll_once, released_by},
	users::PASSWORD_SENTINEL,
};

const FIRST_PASSWORD: &str = "first-password";
const SECOND_PASSWORD: &str = "second-password";

struct Sequence {
	engine: Arc<Engine>,
	sequence: AtomicU64,
}

#[tokio::test]
async fn disabled_user_creation_publishes_both_rows_before_notifying() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	for (user, origin) in [
		(user_id!("@disabled:localhost"), None),
		(user_id!("@remote:elsewhere.invalid"), Some("ldap")),
	] {
		assert_atomic_creation(services, user, origin).await?;
	}

	Ok(())
}

async fn assert_atomic_creation(
	services: &Services,
	user: &UserId,
	origin: Option<&str>,
) -> Result {
	let observed = Arc::new(Sequence {
		engine: services.db.engine.clone(),
		sequence: AtomicU64::new(0),
	});

	let waker = Waker::from(observed.clone());
	let origin_changed = services.db["userid_origin"].watch_raw_prefix_once(user);

	pin_mut!(origin_changed);

	assert!(poll_once(origin_changed.as_mut(), &waker).is_pending());

	let before = services.db.engine.current_sequence();

	services.users.create(user, None, origin).await?;
	let after = services.db.engine.current_sequence();

	assert_eq!(after, before.saturating_add(2));
	assert_eq!(observed.sequence.load(Ordering::SeqCst), after);
	assert!(poll_once(origin_changed.as_mut(), &waker).is_ready());

	assert_eq!(services.users.origin(user).await?, origin.unwrap_or("password"));
	assert!(services.users.exists(user).await);
	assert!(services.users.is_deactivated(user).await?);
	assert!(!services.users.has_password(user).await?);
	assert!(
		services.db["userid_password"]
			.get(user)
			.await?
			.is_empty()
	);

	Ok(())
}

#[tokio::test]
async fn sentinel_creation_keeps_its_active_external_identity() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let user = user_id!("@external:localhost");

	users
		.create(user, Some(PASSWORD_SENTINEL), Some("ldap"))
		.await?;

	assert_eq!(users.origin(user).await?, "ldap");
	assert_eq!(users.password_hash(user).await?, PASSWORD_SENTINEL);
	assert!(users.exists(user).await);
	assert!(!users.is_deactivated(user).await?);
	assert!(!users.has_password(user).await?);
	Ok(())
}

#[tokio::test]
async fn only_the_first_of_two_creations_succeeds() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let users = &services.users;
	let user = user_id!("@race:localhost");
	let password_guard = users.changing_password.lock(user).await;
	let creations = join(
		users.create(user, Some(FIRST_PASSWORD), None),
		users.create(user, Some(SECOND_PASSWORD), None),
	);

	let (first, second) = released_by(password_guard, creations).await;

	first?;
	let error = second.expect_err("a second creation of one user succeeded");

	assert_eq!(error.kind(), ErrorKind::UserInUse);

	let hash = first_password_hash(services, user).await?;

	assert!(verify_password(SECOND_PASSWORD, &hash).is_err());
	Ok(())
}

/// The limit on a user ID counts bytes, and holds for every way an account of
/// this server is made with a password.
///
/// A refused creation writes no row.
#[tokio::test]
async fn a_new_account_has_an_id_of_at_most_255_bytes() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let users = &services.users;

	for origin in ["password", "jwt", "ldap", "oidc"] {
		let longest = user_of_length(255, origin)?;
		let too_long = user_of_length(256, origin)?;
		let password = origin
			.ne("password")
			.then_some(PASSWORD_SENTINEL)
			.or(Some(FIRST_PASSWORD));

		users
			.create(&longest, password, Some(origin))
			.await?;

		let created = users
			.create(&too_long, password, Some(origin))
			.await;

		let created_if_absent = users
			.create_if_absent(&too_long, password, Some(origin))
			.await;

		for refused in [created, created_if_absent] {
			let error = refused.expect_err("an account with an over-long ID was made");

			assert_eq!(error.kind(), ErrorKind::InvalidUsername, "{origin}");
		}

		assert!(!users.exists(&too_long).await, "{origin}");
		assert!(users.origin(&too_long).await.is_err(), "{origin}");
	}

	Ok(())
}

/// Spells a user ID of exactly this many bytes.
///
/// Most of them come from two-byte characters, so a limit that counted
/// characters would let the ID pass.
fn user_of_length(length: usize, prefix: &str) -> Result<OwnedUserId> {
	let fixed = format!("@{prefix}:localhost").len();
	let free = length.saturating_sub(fixed);
	let wide = "\u{e9}".repeat(free / 2);
	let odd = "x".repeat(free % 2);
	let user = format!("@{prefix}{wide}{odd}:localhost");

	assert_eq!(user.len(), length);

	Ok(UserId::parse(user)?)
}

/// An account that exists stays usable however long its ID.
///
/// A remote user is recorded whatever its ID, since that is not ours to judge.
#[tokio::test]
async fn an_over_long_account_that_exists_is_found() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let users = &fixture.services.users;
	let remote = UserId::parse(format!("@{}:elsewhere.invalid", "x".repeat(300)))?;
	let local = user_of_length(300, "stored")?;

	users
		.create_if_absent(&remote, None, None)
		.await?;

	assert!(users.exists(&remote).await);

	// An older version made such accounts through a directory or a provider.
	fixture.services.db["userid_password"].insert(&local, PASSWORD_SENTINEL);
	users
		.create_if_absent(&local, Some(PASSWORD_SENTINEL), Some("jwt"))
		.await
}

async fn first_password_hash(services: &Services, user: &UserId) -> Result<String> {
	let hash = services.users.password_hash(user).await?;

	verify_password(FIRST_PASSWORD, &hash).map(|()| hash)
}

#[tokio::test]
async fn creating_if_absent_keeps_the_account_created_first() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let users = &services.users;
	let user = user_id!("@ensured:localhost");
	let password_guard = users.changing_password.lock(user).await;
	let creations = join(
		users.create(user, Some(FIRST_PASSWORD), None),
		users.create_if_absent(user, None, None),
	);

	let (created, ensured) = released_by(password_guard, creations).await;

	created?;
	ensured?;
	assert!(!users.is_deactivated(user).await?);
	first_password_hash(services, user).await?;
	Ok(())
}

impl Wake for Sequence {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		self.sequence
			.store(self.engine.current_sequence(), Ordering::SeqCst);
	}
}
