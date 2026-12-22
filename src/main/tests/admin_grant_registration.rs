#![cfg(test)]

use std::{pin::pin, time::Duration};

use futures::future::{Either, join, select};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result,
	ruma::{
		OwnedUserId, UserId,
		api::error::ErrorKind,
		events::{
			GlobalAccountDataEventType,
			push_rules::PushRulesEvent,
			room::member::{MembershipState, RoomMemberEventContent},
		},
	},
};
use tuwunel_matrix::pdu::PduBuilder;
use tuwunel_service::{
	Services,
	users::{PASSWORD_SENTINEL, Register},
};

use self::{fixture::boot, timeline::append_pdu};

#[expect(dead_code)] // The fixture uses only the readiness probe.
mod client;

mod fixture;
#[path = "admin_grant_registration/probes.rs"]
mod probes;

#[expect(dead_code)] // Only membership events are appended.
mod timeline;

/// How long registrations must stay waiting on the locked admins room.
///
/// Registration does no hashing here, so both reach the grant well within it;
/// the test checks that they did before releasing the lock.
const LOCK_WAIT: Duration = Duration::from_millis(500);

#[test]
fn refuses_names_once_joined_to_admin_room() -> Result {
	let options = [
		"admin.room.create=true",
		"registration.grant_admin_to_first_user=true",
		"logging.enable=false",
	];

	boot("admin-grant-registration", options, exercise)
}

async fn exercise(services: &Services, _: &str) -> Result {
	let first = local(services, "first")?;

	assert!(registered_admin(services, &first).await?);

	let ghost = local(services, "ghost")?;
	let server_user = &services.globals.server_user;

	member(services, server_user, &ghost, MembershipState::Invite).await?;
	member(services, &ghost, &ghost, MembershipState::Join).await?;

	assert!(services.admin.user_is_admin(&ghost).await);
	assert!(once_joined(services, &ghost).await?);

	refused(services, &ghost).await?;

	assert!(services.admin.user_is_admin(&ghost).await);

	services.admin.revoke_admin(&ghost).await?;

	assert!(!services.admin.user_is_admin(&ghost).await);
	assert!(once_joined(services, &ghost).await?);

	refused(services, &ghost).await?;

	let invited = local(services, "invited")?;

	member(services, server_user, &invited, MembershipState::Invite).await?;

	assert!(!once_joined(services, &invited).await?);

	assert!(!registered_admin(services, &invited).await?);

	let fresh = local(services, "fresh")?;

	assert!(!registered_admin(services, &fresh).await?);

	Ok(())
}

/// Of two registrations reaching the first-user grant together, one is made an
/// admin and the other completes as a plain account.
///
/// The admins room stays locked until both have written their push rules, the
/// last write before the grant, standing in for a change to the room in flight.
#[test]
fn concurrent_first_registrations_grant_one_admin() -> Result {
	let options = [
		"admin.room.create=true",
		"registration.grant_admin_to_first_user=true",
		"logging.enable=false",
	];

	boot("admin-grant-concurrent", options, concurrent)
}

async fn concurrent(services: &Services, _: &str) -> Result {
	let (one, two) = (local(services, "one")?, local(services, "two")?);

	let Some(admin_lock) = services.admin.lock_admin_room().await else {
		return Err!("no admins room to lock");
	};

	let registrations = pin!(join(register(services, &one), register(services, &two)));
	let waiting = pin!(sleep(LOCK_WAIT));

	let registrations = match select(registrations, waiting).await {
		| Either::Right(((), registrations)) => registrations,
		| Either::Left((results, _)) => {
			return Err!("registration did not wait for the admins room: {results:?}");
		},
	};

	let reached = join(has_push_rules(services, &one), has_push_rules(services, &two)).await;

	if reached != (true, true) {
		return Err!("registrations did not reach the first-user grant: {reached:?}");
	}

	drop(admin_lock);

	let (first, second) = registrations.await;

	first?;
	second?;

	let (admin, state_cache) = (&services.admin, &services.state_cache);
	let admins = join(admin.user_is_admin(&one), admin.user_is_admin(&two)).await;

	let plain = match admins {
		| (true, false) => &two,
		| (false, true) => &one,
		| admins => return Err!("expected exactly one admin, got {admins:?}"),
	};

	let admin_room = admin.get_admin_room().await?;

	assert!(services.users.exists(plain).await);
	assert!(!state_cache.is_invited(plain, &admin_room).await);
	assert_eq!(state_cache.room_joined_count(&admin_room).await?, 2);

	Ok(())
}

fn local(services: &Services, localpart: &str) -> Result<OwnedUserId> {
	UserId::parse_with_server_name(localpart, services.globals.server_name()).map_err(Into::into)
}

async fn registered_admin(services: &Services, user_id: &UserId) -> Result<bool> {
	register(services, user_id).await?;

	assert!(services.users.exists(user_id).await);

	let admin = services.admin.user_is_admin(user_id).await;

	Ok(admin)
}

/// Registers as single sign-on does.
///
/// Its password sentinel is stored without hashing, so concurrent registrations
/// reach the first-user grant within the test's wait.
async fn register(services: &Services, user_id: &UserId) -> Result {
	services
		.users
		.full_register(Register {
			user_id: Some(user_id),
			password: Some(PASSWORD_SENTINEL),
			origin: Some("sso"),
			grant_first_user_admin: true,
			..Default::default()
		})
		.await
}

async fn has_push_rules(services: &Services, user_id: &UserId) -> bool {
	services
		.account_data
		.get_global::<PushRulesEvent>(user_id, GlobalAccountDataEventType::PushRules)
		.await
		.is_ok()
}

async fn member(
	services: &Services,
	sender: &UserId,
	user_id: &UserId,
	membership: MembershipState,
) -> Result {
	let admin_room = services.admin.get_admin_room().await?;
	let event = PduBuilder::state(user_id.as_str(), &RoomMemberEventContent::new(membership));

	append_pdu(services, sender, &admin_room, event)
		.await
		.map(drop)
}

async fn once_joined(services: &Services, user_id: &UserId) -> Result<bool> {
	let admin_room = services.admin.get_admin_room().await?;

	let joined = services
		.state_cache
		.once_joined(user_id, &admin_room)
		.await;

	Ok(joined)
}

async fn refused(services: &Services, user_id: &UserId) -> Result {
	let error = register(services, user_id)
		.await
		.expect_err("joined name registered");

	assert_eq!(error.kind(), ErrorKind::UserInUse);
	assert!(!services.users.exists(user_id).await);

	let error = services
		.users
		.create(user_id, None, None)
		.await
		.expect_err("joined name created");

	assert_eq!(error.kind(), ErrorKind::UserInUse);
	assert!(!services.users.exists(user_id).await);

	Ok(())
}
