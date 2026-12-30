//! A room's counts and servers are rebuilt from whole reads of its member rows
//! or left as they were.
//!
//! The reads fail for real: a test overwrites the table files of one column,
//! and writes back what they held to repair it.

use futures::TryStreamExt;
use ruma::{
	OwnedServerName, RoomId, events::room::member::MembershipState, room_id, server_name, user_id,
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::Txn;

use crate::{
	Services,
	test_utils::{damage, fixture, set_membership},
};

const JOINED: &str = "roomuserid_joined";

type Aggregates = ([u64; 3], Vec<OwnedServerName>);

/// A failed read of any member row, or of the recorded servers, leaves the
/// room's counts and servers as they were.
///
/// A short read of the joined members would drop every server past it.
#[tokio::test]
async fn an_unreadable_walk_leaves_the_counts() -> Result {
	let config = Figment::new()
		.merge(("admin.room.create", false))
		.merge(("rocksdb.cache_capacity_mb", 0.0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let cache = &services.state_cache;
	let room = room_id!("!aggregate:localhost");
	let expected = seed(services, room).await?;
	let joiner = [room.as_bytes(), b"\xFF@erin:localhost"].concat();

	for column in [JOINED, "roomuserid_invitecount", "roomuserid_knockedcount", "roomserverids"] {
		let damage = damage(services, column).await?;
		let recount = cache.update_joined_count(room).await;
		let joining = Txn::insert(&services.db[JOINED], [(&joiner, 1_u64.to_be_bytes())]);
		let staged = cache.stage_joined_count(joining, room).await;

		damage.repair()?;

		assert_eq!(staged.len(), 1, "{column}: the write keeps its own row alone");
		assert!(recount.is_err_and(|error| error.is_io()), "{column}: the error is returned");
		assert_eq!(
			aggregates(services, room).await?,
			expected,
			"{column}: the room is unchanged"
		);
	}

	cache.update_joined_count(room).await?;

	assert_eq!(aggregates(services, room).await?, expected, "a whole read counts the same");

	Ok(())
}

/// A member row whose user part is no user ID is left out of the counts, and
/// the rest are counted.
///
/// The row was read successfully. A storage error would leave every count
/// unchanged.
#[tokio::test]
async fn a_malformed_member_row_is_left_out() -> Result {
	let Some(fixture) = fixture(Figment::new().merge(("admin.room.create", false))).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!malformed:localhost");
	let expected = seed(services, room).await?;
	let malformed = [room.as_bytes(), b"\xFFnobody"].concat();

	services.db[JOINED].insert(&malformed, 1_u64.to_be_bytes());

	let recount = services
		.state_cache
		.update_joined_count(room)
		.await;

	assert!(recount.is_ok(), "a malformed row fails no recount: {recount:?}");
	assert_eq!(aggregates(services, room).await?, expected, "and is not counted");

	Ok(())
}

/// Seeds two members on two servers, one invited user and one knocking.
///
/// Each of the four reads then has a row of its own to miss.
async fn seed(services: &Services, room: &RoomId) -> Result<Aggregates> {
	for (user_id, membership) in [
		(user_id!("@alice:localhost"), MembershipState::Join),
		(user_id!("@bob:remote.example"), MembershipState::Join),
		(user_id!("@carol:localhost"), MembershipState::Invite),
		(user_id!("@dave:localhost"), MembershipState::Knock),
	] {
		set_membership(services, room, user_id, membership).await?;
	}

	let servers = [server_name!("localhost"), server_name!("remote.example")];
	let expected = ([2, 1, 1], servers.map(ToOwned::to_owned).to_vec());

	assert_eq!(aggregates(services, room).await?, expected, "the seeded room");

	Ok(expected)
}

async fn aggregates(services: &Services, room: &RoomId) -> Result<Aggregates> {
	let cache = &services.state_cache;
	let servers = cache
		.try_room_servers(room)
		.map_ok(ToOwned::to_owned)
		.try_collect()
		.await?;

	let joined = cache.room_joined_count(room).await?;
	let invited = cache.room_invited_count(room).await?;
	let knocked = cache.room_knocked_count(room).await?;

	Ok(([joined, invited, knocked], servers))
}
