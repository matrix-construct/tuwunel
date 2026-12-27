//! The end of a user's last join outlives the departure row that recorded it.
//!
//! The once-joined row keeps it from the first later change until the next
//! join.

use ruma::{RoomId, UserId, events::room::member::MembershipState, room_id, user_id};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_database::serialize_key;

use super::super::FORGOTTEN_JOIN;
use crate::{
	Services,
	test_utils::{alice, fixture, membership_update, one_write, readable},
};

/// The stored bytes of a once-joined row, if there is one.
type OnceJoined = Option<Vec<u8>>;

/// Each change after a departure leaves the end of the join where it was.
///
/// Older builds left the row empty, and so does a first departure; the first
/// change after it stores the departure's position. A later join empties the row
/// again, and the departure that ends that join is the new end.
#[tokio::test]
async fn a_later_change_keeps_the_end_of_the_join() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let changes = [
		(room_id!("!banned:localhost"), MembershipState::Ban),
		(room_id!("!invited:localhost"), MembershipState::Invite),
		(room_id!("!knocking:localhost"), MembershipState::Knock),
	];

	for (room, change) in changes {
		let set = async |membership, count| set_alice(services, room, membership, count).await;
		let kept = || kept(services, room, alice());
		let end = async || {
			services
				.state_cache
				.last_join_end(room, alice())
				.await
		};

		set(MembershipState::Join, 1).await?;

		assert_eq!((kept()?, end().await?), (Some(vec![]), None), "{change}: joined");

		set(MembershipState::Leave, 2).await?;
		set(MembershipState::Leave, 2).await?;

		assert_eq!((kept()?, end().await?), (Some(vec![]), Some(2)), "{change}: left, replayed");

		set(change.clone(), 3).await?;

		assert_eq!((kept()?, end().await?), (Some(position(2)), Some(2)), "{change}");

		set(MembershipState::Leave, 4).await?;

		assert_eq!((kept()?, end().await?), (Some(position(2)), Some(2)), "{change}: left again");

		set(MembershipState::Join, 5).await?;

		assert_eq!((kept()?, end().await?), (Some(vec![]), None), "{change}: rejoined");

		set(MembershipState::Leave, 6).await?;

		assert_eq!((kept()?, end().await?), (Some(vec![]), Some(6)), "{change}: left for good");
	}

	Ok(())
}

/// Forgetting a room outlives a later invite, which removes the tombstone.
///
/// The invite stores the marker in the once-joined row in its place, so a
/// decline does not read as the end of the forgotten join.
#[tokio::test]
async fn a_forgotten_join_stays_forgotten_until_the_next() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let room = room_id!("!forgotten:localhost");
	let set = async |membership, count| set_alice(services, room, membership, count).await;

	set(MembershipState::Join, 1).await?;
	set(MembershipState::Leave, 2).await?;

	state_cache.forget(room, alice()).await?;

	assert_eq!(kept(services, room, alice())?, Some(vec![]), "the tombstone tells it");
	assert_eq!(state_cache.last_join_end(room, alice()).await?, None, "forgotten");

	set(MembershipState::Invite, 3).await?;

	assert_eq!(kept(services, room, alice())?.as_deref(), Some(FORGOTTEN_JOIN), "invited");

	set(MembershipState::Leave, 4).await?;

	assert_eq!(state_cache.get_left_count(room, alice()).await?, 4, "the invite declined");
	assert_eq!(state_cache.last_join_end(room, alice()).await?, None, "still forgotten");

	set(MembershipState::Join, 5).await?;
	set(MembershipState::Leave, 6).await?;

	assert_eq!(state_cache.last_join_end(room, alice()).await?, Some(6), "a new join's end");

	Ok(())
}

/// A user who never joined gets no row, and a remote user's row stays empty.
///
/// A row would make a declined invitee a former member. Nobody here reads as a
/// remote user, so nothing is spent on theirs.
#[tokio::test]
async fn only_a_local_join_has_its_end_kept() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!others:localhost");
	let remote = user_id!("@remote:remote.example");

	set_alice(services, room, MembershipState::Invite, 1).await?;
	set_alice(services, room, MembershipState::Leave, 2).await?;
	set_alice(services, room, MembershipState::Ban, 3).await?;

	set_user(services, room, remote, MembershipState::Join, 4).await?;
	set_user(services, room, remote, MembershipState::Leave, 5).await?;
	set_user(services, room, remote, MembershipState::Ban, 6).await?;

	let end = services
		.state_cache
		.last_join_end(room, alice())
		.await?;

	assert_eq!((kept(services, room, alice())?, end), (None, None), "never joined");
	assert_eq!(kept(services, room, remote)?, Some(vec![]), "a remote user");

	Ok(())
}

/// Deleting a room forgets it for the local users whose rows it removes.
///
/// If the room returns, declining an invite leaves it forgotten. A user who never joined still gets no row, and one whose
/// leave rows survive keeps their end.
#[tokio::test]
async fn a_deleted_room_is_forgotten() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let room = room_id!("!deleted:localhost");
	let invitee = user_id!("@invitee:localhost");
	let set = async |membership, count| set_alice(services, room, membership, count).await;
	let end = || state_cache.last_join_end(room, alice());

	for (last, force, expected) in [
		(MembershipState::Invite, false, None),
		(MembershipState::Knock, false, None),
		(MembershipState::Join, false, None),
		(MembershipState::Ban, false, Some(2)),
		(MembershipState::Ban, true, None),
	] {
		set(MembershipState::Join, 1).await?;
		set(MembershipState::Leave, 2).await?;
		set(last.clone(), 3).await?;
		set_user(services, room, invitee, MembershipState::Invite, 4).await?;

		state_cache
			.delete_room_join_counts(room, force)
			.await?;

		let deleted = end().await?;

		assert!(state_cache.once_joined(alice(), room).await, "{last}: the marker is gone");
		assert_eq!(kept(services, room, invitee)?, None, "{last}: never joined");

		set(MembershipState::Invite, 5).await?;
		set(MembershipState::Leave, 6).await?;

		assert_eq!((deleted, end().await?), (expected, expected), "{last}, forced: {force}");
	}

	Ok(())
}

/// The end is kept in the write that replaces the departure's row.
///
/// A crash between two writes would lose it for good, or keep it for a change
/// that never happened.
#[tokio::test]
async fn the_end_commits_with_the_change_that_replaces_it() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let changes = [
		(room_id!("!banned:localhost"), MembershipState::Ban, "roomuserid_leftcount"),
		(
			room_id!("!invited:localhost"),
			MembershipState::Invite,
			"roomuserid_invitecount",
		),
		(
			room_id!("!knocking:localhost"),
			MembershipState::Knock,
			"roomuserid_knockedcount",
		),
	];

	for (room, change, map) in changes {
		set_alice(services, room, MembershipState::Join, 1).await?;
		set_alice(services, room, MembershipState::Leave, 2).await?;

		let rows = [
			("roomuseroncejoinedids", serialize_key((alice(), room))?),
			(map, serialize_key((room, alice()))?),
		];

		let replaced = matches!(change, MembershipState::Invite | MembershipState::Knock);
		let update = membership_update(room, alice(), change.clone(), 3);
		let update = services.state_cache.update_membership(update);
		let seen = one_write(services, &rows, update, move |services| {
			kept(services, room, alice()).is_ok_and(|kept| kept == Some(position(2)))
				&& readable(services, map, (room, alice()))
				&& readable(services, "roomuserid_leftcount", (room, alice())) != replaced
		})
		.await?;

		assert_eq!(seen, [Some(true); 2], "{change}: the end and the change in one write");
	}

	Ok(())
}

async fn set_alice(
	services: &Services,
	room_id: &RoomId,
	membership: MembershipState,
	count: u64,
) -> Result {
	set_user(services, room_id, alice(), membership, count).await
}

async fn set_user(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	membership: MembershipState,
	count: u64,
) -> Result {
	let update = membership_update(room_id, user_id, membership, count);

	services
		.state_cache
		.update_membership(update)
		.await
}

fn kept(services: &Services, room_id: &RoomId, user_id: &UserId) -> Result<OnceJoined> {
	let key = serialize_key((user_id, room_id))?;

	services.db["roomuseroncejoinedids"]
		.get_blocking(&key)
		.present()
		.map(|value| value.map(|value| value.to_vec()))
}

fn position(count: u64) -> Vec<u8> { count.to_be_bytes().to_vec() }
