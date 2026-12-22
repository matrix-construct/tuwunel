use std::{
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Wake, Waker},
};

use futures::{future::join, pin_mut};
use ruma::{UserId, api::error::ErrorKind, user_id};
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
