mod state;

use std::time::Duration;

use futures::future::try_join;
use ruma::{
	CanonicalJsonObject, RoomId, UserId, event_id, events::room::member::MembershipState,
	room_id, user_id,
};
use serde_json::{from_value, json, to_vec};
use tokio::{
	net::TcpListener,
	time::{Instant, pause},
};
use tuwunel_core::{Result, config::Figment, result::NotFound, utils::future::within};
use tuwunel_database::serialize_to_vec;

use crate::{
	Services,
	test_utils::{
		alice, asked, bob, fixture, loopback, pdu_id, pdu_json, readable, save_member_state,
		set_membership,
	},
};

const PENDING: &str = "pendingredactions";
const VERSION: &str = "roomid_version";

/// How long a leave has to reach the server it asks; only a failing test waits
/// it out.
const REACHED: Duration = Duration::from_secs(10);

#[tokio::test]
async fn purge_clears_the_rooms_markers_and_version() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let timeline = &services.timeline;
	let metadata = &services.pdu_metadata;
	let room = room_id!("!purged:localhost");
	let foreign_room = room_id!("!foreign:localhost");
	let sender = user_id!("@sender:localhost");
	let accepted = event_id!("$accepted:localhost");
	let outlier = event_id!("$outlier:localhost");
	let foreign = event_id!("$foreign:localhost");
	let unreadable = event_id!("$unreadable:localhost");
	let redaction = event_id!("$redaction:localhost");
	let pending = (room, outlier, redaction);
	let foreign_pending = (foreign_room, foreign, redaction);
	let id = pdu_id(1);
	let content = json!({"msgtype": "m.text", "body": "purge"});
	let pdu = pdu_json(accepted, room, sender, "m.room.message", &content);

	services.db["roomid_shortroomid"].insert(room, 1_u64.to_be_bytes());
	services.db["pduid_pdu"].insert(&id, to_vec(&pdu)?);
	services.db["eventid_pduid"].insert(accepted, id.as_bytes());
	for (event, owner) in [(outlier, room), (foreign, foreign_room)] {
		let pdu = pdu_json(event, owner, sender, "m.room.message", &content);
		let pdu: CanonicalJsonObject = from_value(pdu)?;

		timeline.add_pdu_outlier(event, &pdu);
	}

	for event in [accepted, outlier, foreign, unreadable] {
		metadata.mark_event_soft_failed(event);
	}

	for key in [pending, foreign_pending] {
		services.db[PENDING].insert(&serialize_to_vec(key)?, []);
	}

	for room in [room, foreign_room] {
		services.db[VERSION].insert(room, b"11");
	}

	purge(services, room).await?;

	assert!(!timeline.pdu_exists(accepted).await, "purge deletes the accepted event");
	assert!(
		!metadata.is_event_soft_failed(outlier).await?,
		"purge clears the outlier's marker"
	);

	assert!(
		!metadata.is_event_soft_failed(accepted).await?,
		"purge clears the accepted marker before deleting its event"
	);

	assert!(metadata.is_event_soft_failed(foreign).await?, "another room's marker survives");

	assert!(
		metadata.is_event_soft_failed(unreadable).await?,
		"an unattributable marker survives"
	);

	assert!(
		!readable(services, PENDING, pending),
		"purge deletes the room's pending redactions"
	);

	assert!(readable(services, PENDING, foreign_pending), "and keeps another room's");
	let version = services.db[VERSION].get(room).await;
	let foreign_version = services.db[VERSION].get(foreign_room).await;

	assert!(version.is_missing(), "purge deletes the room's stored version");
	assert!(foreign_version.is_ok(), "and keeps another room's");

	Ok(())
}

async fn purge(services: &Services, room: &RoomId) -> Result {
	let lock = services.state.mutex.lock(room).await;
	let force = false;

	services
		.delete
		.delete_room(room, force, lock)
		.await
		.map(drop)
}

/// The last local member leaves through another server in the room, and the room
/// is deleted.
///
/// That server is unreachable, and the room is deleted all the same.
#[tokio::test]
async fn the_last_local_leave_asks_another_server() -> Result {
	let Some(fixture) = fixture(deleting()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!last:localhost");

	shared_room(services, room, user_id!("@carol:127.0.0.1:2")).await?;
	leave(services, room, alice()).await?;

	let joined = services
		.state_cache
		.is_joined(alice(), room)
		.await;

	assert!(asked(services, "127.0.0.1:2").await?, "the other server was not asked");
	assert!(!joined, "alice is still joined");
	assert!(deleted(services, room).await, "the room was not deleted");

	Ok(())
}

/// While another local user is joined or invited, a leave is made here and the
/// room stays.
///
/// This server's own queue then survives to deliver the leave.
#[tokio::test]
async fn a_leave_before_the_last_keeps_the_room() -> Result {
	let Some(fixture) = fixture(deleting()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;

	for (room, membership) in [
		(room_id!("!joined:localhost"), MembershipState::Join),
		(room_id!("!invited:localhost"), MembershipState::Invite),
	] {
		shared_room(services, room, user_id!("@carol:127.0.0.1:2")).await?;
		set_membership(services, room, bob(), membership.clone()).await?;
		leave(services, room, alice()).await?;

		assert!(state_cache.is_left(alice(), room).await, "{membership}: alice has not left");
		assert_eq!(
			state_cache.user_membership(bob(), room).await,
			Some(membership.clone()),
			"{membership}: bob's membership changed"
		);

		assert!(!deleted(services, room).await, "{membership}: the room was deleted");
	}

	assert!(!asked(services, "127.0.0.1:2").await?, "another server was asked");

	Ok(())
}

/// Leaving again a room no local user is in asks none of its servers.
///
/// None would take a leave from someone who already left. The room is still
/// deleted.
#[tokio::test]
async fn leaving_a_room_again_asks_nobody() -> Result {
	let Some(fixture) = fixture(deleting()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!again:localhost");

	shared_room(services, room, user_id!("@carol:127.0.0.1:2")).await?;
	save_member_state(services, room, alice(), "leave").await?;
	set_membership(services, room, alice(), MembershipState::Leave).await?;
	leave(services, room, alice()).await?;

	assert!(!asked(services, "127.0.0.1:2").await?, "another server was asked");
	assert!(deleted(services, room).await, "the room was not deleted");

	Ok(())
}

/// A server that accepts the connection and never answers holds the last leave
/// only until its limit, and the room is still deleted.
///
/// The clock stops once the server is reached, so the limit passes at once. The
/// client's own timeouts are set far beyond it.
#[tokio::test]
async fn a_server_that_never_answers_holds_the_leave_only_so_long() -> Result {
	let config = deleting()
		.merge(("network.http.conn_timeout", 600))
		.merge(("network.http.total_timeout", 600))
		.merge(("federation.transport.timeout", 600));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!stalled:localhost");
	let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
	let member = UserId::parse(format!("@carol:{}", listener.local_addr()?))?;

	shared_room(services, room, &member).await?;

	let started = Instant::now();
	let reached = async {
		let accepted = listener.accept();
		let connection = within(REACHED, accepted, "the server was never asked").await??;

		pause();
		Ok(connection)
	};

	let ((), _connection) = try_join(leave(services, room, alice()), reached).await?;
	let waited = started.elapsed();

	assert!(waited >= Duration::from_secs(30), "the server had {waited:?} to answer");
	assert!(waited < Duration::from_secs(60), "the leave waited {waited:?}");
	assert!(deleted(services, room).await, "the room was not deleted");

	Ok(())
}

fn deleting() -> Figment { loopback().merge(("rooms.delete_after_leave", true)) }

async fn shared_room(services: &Services, room: &RoomId, member: &UserId) -> Result {
	services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	for user in [alice(), member] {
		set_membership(services, room, user, MembershipState::Join).await?;
	}

	Ok(())
}

async fn leave(services: &Services, room: &RoomId, user: &UserId) -> Result {
	let state_lock = services.state.mutex.lock(room).await;

	services
		.delete
		.leave_and_delete_if_last(user, room, None, state_lock)
		.await
}

async fn deleted(services: &Services, room: &RoomId) -> bool {
	services
		.short
		.get_shortroomid(room)
		.await
		.is_err()
}
