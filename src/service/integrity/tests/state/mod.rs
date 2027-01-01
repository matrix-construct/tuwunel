//! Room state rows that do not decode.
//!
//! The live state readers trust the room's state pointer to decode, and the
//! checks do not. They report a malformed pointer, a damaged row of the state's
//! version, and a pointer to a state without a version. The room version route
//! then reads the create event's accepted copy before its outlier, as the live
//! reader does.

use futures::{TryFutureExt, future::try_join};
use ruma::{
	RoomId, RoomVersionId, event_id,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id, user_id,
};
use serde_json::json;
use tuwunel_core::{Err, Result, config::Figment};
use tuwunel_database::{Json, serialize_key};
use tuwunel_matrix::PduCount;

use super::{Summary, overlong, seed_room_state, store, walk};
use crate::{
	Services,
	migrations::fresh,
	rooms::{
		manifold::key::{MainKey, Position},
		timeline::Mapped,
	},
	test_utils::{
		damage, damage_state, fixture, manifold_fixture, manifold_room, pdu_json, set_room_state,
		store_unplaced_state, with_field, with_state_key, without_admin_room,
	},
};

#[tokio::test]
async fn checks_report_a_state_with_no_version() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");

	seed(services, room).await?;

	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	damage_state(services, shortstatehash);
	assert_malformed(services).await
}

#[tokio::test]
async fn checks_report_an_overlong_state_pointer() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");

	seed(services, room).await?;

	let shortstatehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;

	let overlong = overlong(shortstatehash);

	services.db["roomid_shortstatehash"].insert(room.as_bytes(), overlong);

	assert_malformed(services).await
}

/// A room whose pointer names a handle without a version has damaged state.
///
/// The legacy snapshot under the handle is complete and holds Alice's join, so a
/// check that fell back to it would find nothing wrong.
#[tokio::test]
async fn a_pointer_with_no_version_is_damage() -> Result {
	let Some(fixture) = fixture(without_admin_room()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");

	seed(services, room).await?;

	let unplaced = store_unplaced_state(services, room).await?;

	set_room_state(services, room, unplaced).await;

	let damaged = services
		.state_accessor
		.room_state_checked(room)
		.await
		.is_ok_and(|state| matches!(state, Mapped::Damaged));

	assert!(damaged, "a state without a version is not damaged");
	assert_malformed(services).await
}

#[tokio::test]
async fn room_version_reads_the_accepted_create_copy_first() -> Result {
	let config = Figment::new()
		.merge(("admin.room.create", false))
		.merge(("cache.pdu_capacity", 0))
		.merge(("rocksdb.cache_capacity_mb", 0.0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!room:localhost");
	let alice = user_id!("@alice:localhost");
	let create = event_id!("$create:localhost");
	let content = |version: &str| json!({ "creator": alice, "room_version": version });
	let outlier = pdu_json(create, room, alice, "m.room.create", &content("11"));
	let state = [(1, create, "m.room.create", "", content("10"))];

	fresh(services).await?;
	seed_room_state(services, room, alice, &state).await?;

	// With no event cache, the flushed accepted copy waits on a disk read while the
	// outlier copy is in the memtable, so a race would read the outlier first.
	services.db["pduid_pdu"].sort()?;
	services.db["eventid_outlierpdu"].raw_put(create, Json(with_state_key(outlier, "")));

	let version = services.state.room_version_checked(room).await?;

	assert!(matches!(version, Mapped::Event(RoomVersionId::V10)));

	Ok(())
}

#[tokio::test]
async fn checked_reads_route_by_meta_row() -> Result {
	let Some((fixture, seeded)) = manifold_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let room_id = &seeded.room_id;
	let members = [
		(user_id!("@alice:localhost"), Some(MembershipState::Join)),
		(user_id!("@bob:localhost"), Some(MembershipState::Leave)),
		(user_id!("@carol:localhost"), None),
		(user_id!("@dave:localhost"), None),
	];

	let create = accessor
		.room_state_get_id_checked(room_id, &StateEventType::RoomCreate, "")
		.await?;

	assert!(
		matches!(&create, Mapped::Event(event_id) if event_id == event_id!("$create")),
		"the create event of the room's state"
	);

	let Mapped::Event(state) = accessor.room_state_checked(room_id).await? else {
		return Err!("The room's state reads as damaged.");
	};

	for (user_id, membership) in &members {
		let member = accessor.get_member_checked(&state, user_id).await;

		assert!(
			reads_as(&member, membership.as_ref()),
			"{user_id} does not read as {membership:?}"
		);
	}

	Ok(())
}

#[tokio::test]
async fn checks_report_damaged_manifold_rows_and_go_on() -> Result {
	let config = Figment::new()
		.merge(("admin.room.create", false))
		.merge(("cache.state_capacity", 0));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let seeded = manifold_room(services).await?;
	let (room, [anchor, _, side]) = (&seeded.room_id, seeded.versions);
	let alice = user_id!("@alice:localhost");
	let members = [alice, user_id!("@bob:localhost"), user_id!("@carol:localhost")];

	fresh(services).await?;
	set_room_state(services, room, side).await;
	seed_redaction(services, room).await?;

	members
		.into_iter()
		.zip(1..)
		.for_each(|(user_id, count)| {
			services
				.state_cache
				.mark_as_joined(user_id, room, PduCount::Normal(count));
		});

	// The side version reads both cells at its anchor.
	let create: MainKey<'_> = (room, "m.room.create", "", Position(anchor));
	let member: MainKey<'_> = (room, "m.room.member", alice.as_str(), Position(anchor));
	let bob_joined = services
		.short
		.get_shorteventid(event_id!("$bob"))
		.await?;

	for cell in [create, member] {
		services.db["roomcellposition_shorteventid"].insert(&serialize_key(cell)?, [1_u8, 2, 3]);
	}

	services.db["shorteventid_eventid"].del(bob_joined);

	let over_cells = malformed(services).await;

	services.db["shortstatehash_statemeta"].insert(&side.to_be_bytes(), []);

	let over_meta = malformed(services).await;
	let damage = damage(services, "shortstatehash_statemeta").await?;
	let over_fault = walk(services, "joined-members").await;

	damage.repair()?;

	assert_eq!(over_cells, Ok([2, 1]), "Alice's cell, Bob's event ID and the create cell");
	assert_eq!(over_meta, Ok([3, 1]), "a damaged meta row, for each row that needs it");
	assert!(over_fault.is_err_and(|error| error.is_io()), "a failed read ends the check");

	Ok(())
}

fn reads_as(
	member: &Result<Mapped<RoomMemberEventContent>>,
	membership: Option<&MembershipState>,
) -> bool {
	match member {
		| Ok(Mapped::Event(member)) => membership == Some(&member.membership),
		| Ok(Mapped::Damaged) => false,
		| Err(error) => membership.is_none() && error.is_missing(),
	}
}

// Counts the malformed mappings `joined-members` and `unrecorded-redactions` find.
async fn malformed(services: &Services) -> Result<[u64; 2], String> {
	let summaries =
		try_join(walk(services, "joined-members"), walk(services, "unrecorded-redactions"));

	let count = |summary: Summary| {
		summary
			.counts
			.get("malformed-mapping")
			.copied()
			.unwrap_or_default()
	};

	summaries
		.map_ok(|(joined, redactions)| [joined, redactions].map(count))
		.map_err(|error| error.to_string())
		.await
}

/// Seeds a room that both checks reach through its current state.
///
/// The state holds a create event and a joined member, and the room holds one
/// redaction.
async fn seed(services: &Services, room: &RoomId) -> Result {
	let alice = user_id!("@alice:localhost");
	let create = json!({ "creator": alice, "room_version": "10" });
	let state = [
		(1, event_id!("$create:localhost"), "m.room.create", "", create),
		(
			2,
			event_id!("$alice:localhost"),
			"m.room.member",
			alice.as_str(),
			json!({ "membership": "join" }),
		),
	];

	fresh(services).await?;
	seed_room_state(services, room, alice, &state).await?;
	services
		.state_cache
		.mark_as_joined(alice, room, PduCount::Normal(3));

	seed_redaction(services, room).await
}

/// Seeds one redaction in the room.
///
/// The database is marked as one an origin recording redactions by reference
/// opened, which the check asks for.
async fn seed_redaction(services: &Services, room: &RoomId) -> Result {
	let alice = user_id!("@alice:localhost");
	let redaction = event_id!("$redaction:localhost");
	let redacts = pdu_json(redaction, room, alice, "m.room.redaction", &json!({}));
	let redacts = with_field(redacts, "redacts", json!("$target:localhost"));
	let shortroomid = services.short.get_shortroomid(room).await?;

	services.db["global"].insert("unembed_unsigned_info", []);
	store(services, shortroomid, 4, redaction, &redacts);

	Ok(())
}

async fn assert_malformed(services: &Services) -> Result {
	for check in ["joined-members", "unrecorded-redactions"] {
		let summary = walk(services, check).await?;

		assert_eq!(summary.counts.get("malformed-mapping"), Some(&1), "{check}");
		assert_eq!(summary.findings(), 1, "{check}");
	}

	Ok(())
}
