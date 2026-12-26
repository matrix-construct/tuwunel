use std::{net::TcpListener, time::Duration};

use http::StatusCode;
use ruma::{
	OwnedServerName, RoomId, UserId,
	api::error::{Error as RumaError, ErrorBody, ErrorKind, StandardErrorBody},
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	room_id,
	serde::Raw,
	user_id,
};
use serde_json::json;
use tuwunel_core::{Error, Result, config::Figment, err, utils::future::within};
use tuwunel_matrix::pdu::{MAX_PDU_BYTES, check_size};

use super::{RemoteLeave, Through, Untaken, untaken};
use crate::{
	Services,
	federation::Classification,
	rooms::state_cache::MembershipUpdate,
	test_utils::{
		asked, fixture, loopback, membership_update, save_member_state, set_membership,
	},
};

/// An error relayed from the policy server refuses the leave, whatever its code.
///
/// A remote template can leave too little space for the signature. That failure
/// says nothing about the policy server's verdict.
#[test]
fn only_a_relayed_error_refuses_a_leave_for_its_size() {
	let no_room = check_size(&"a".repeat(MAX_PDU_BYTES)).expect_err("over the size limit");
	let body = StandardErrorBody::new(ErrorKind::TooLarge, "Refused.".into());
	let relayed = RumaError::new(StatusCode::PAYLOAD_TOO_LARGE, ErrorBody::Standard(body));
	let withheld = err!(Request(Forbidden("Refused.")));

	assert!(matches!(untaken(no_room), Untaken::Failed(_)));
	assert!(matches!(untaken(Error::Ruma(relayed)), Untaken::Refused(_)));
	assert!(matches!(untaken(withheld), Untaken::Refused(_)));
}

/// Withdrawing a knock on a room this server is not in tries make_leave at
/// the room's server, then clears the knock here.
///
/// Nothing listens at the room's server, so the make_leave attempt shows as
/// that server's recorded failure.
#[tokio::test]
async fn withdrawing_a_remote_knock_asks_the_room() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!knock:127.0.0.1:2");
	let user_id = user_id!("@alice:localhost");

	pending(services, room_id, user_id, MembershipState::Knock, "@creator:127.0.0.1:2").await?;
	leave(services, room_id, user_id).await?;

	let state_cache = &services.state_cache;

	assert!(asked(services, "127.0.0.1:2").await?, "the room was not asked");
	assert!(!state_cache.is_knocked(user_id, room_id).await, "the knock remains");
	assert!(state_cache.is_left(user_id, room_id).await, "the room is not left");

	Ok(())
}

/// Rejecting an invite to a room this server is not in tries make_leave at
/// the room's server.
///
/// Room state holds no member event for the user, which sends a leave that is
/// not a knock's withdrawal through the room as well.
#[tokio::test]
async fn rejecting_a_remote_invite_asks_the_room() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!invite:127.0.0.1:5");
	let user_id = user_id!("@alice:localhost");

	pending(services, room_id, user_id, MembershipState::Invite, "@creator:127.0.0.1:5").await?;
	leave(services, room_id, user_id).await?;

	let state_cache = &services.state_cache;

	assert!(asked(services, "127.0.0.1:5").await?, "the room was not asked");
	assert!(!state_cache.is_invited(user_id, room_id).await, "the invite remains");
	assert!(state_cache.is_left(user_id, room_id).await, "the room is not left");

	Ok(())
}

/// Leaving a room this server knows nothing of tries make_leave at its server.
///
/// A decline that reached nobody has already cleared the invite here, so this is
/// how the user can still tell the inviter.
#[tokio::test]
async fn leaving_an_unknown_room_asks_the_room() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!unknown:127.0.0.1:7");

	leave(services, room_id, user_id!("@alice:localhost")).await?;

	assert!(asked(services, "127.0.0.1:7").await?, "the room was not asked");

	Ok(())
}

#[tokio::test]
async fn withdrawing_a_knock_after_this_server_left_asks_the_room() -> Result {
	withdrawal_after_this_server_left(MembershipState::Knock, "127.0.0.1:4").await
}

/// Withdraws a former member's knock or invite, and expects the room asked.
///
/// The room state kept from before shows the user's old leave, which a knock or
/// an invite stored only as a summary does not replace.
async fn withdrawal_after_this_server_left(membership: MembershipState, server: &str) -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = &RoomId::parse(format!("!left:{server}"))?;
	let user_id = user_id!("@alice:localhost");
	let member = StateEventType::RoomMember;

	save_member_state(services, room_id, user_id, "leave").await?;

	let held = services
		.state_accessor
		.room_state_get_content::<RoomMemberEventContent>(room_id, &member, user_id.as_str())
		.await?
		.membership;

	assert_eq!(held, MembershipState::Leave, "room state lacks the old leave");

	pending(services, room_id, user_id, membership, &format!("@creator:{server}")).await?;
	leave(services, room_id, user_id).await?;

	let state_cache = &services.state_cache;

	assert!(asked(services, server).await?, "the room was not asked");
	assert!(state_cache.is_left(user_id, room_id).await, "the room is not left");

	Ok(())
}

#[tokio::test]
async fn rejecting_an_invite_after_this_server_left_asks_the_room() -> Result {
	withdrawal_after_this_server_left(MembershipState::Invite, "127.0.0.1:6").await
}

/// A server that takes the connection and never answers delays a declined
/// invite only up to the limit.
///
/// It is given its share of the limit while another is left to ask, which gets
/// its turn within the same limit.
#[tokio::test]
async fn a_silent_server_does_not_hold_up_a_declined_invite() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let user_id = user_id!("@alice:localhost");
	let alone = silent()?;
	let first = silent()?;
	let second = silent()?;
	let rooms = [
		(RoomId::parse(format!("!alone:{}", alone.1))?, &alone),
		(RoomId::parse(format!("!shared:{}", first.1))?, &second),
	];

	for (room_id, (_, inviter)) in &rooms {
		let creator = format!("@creator:{inviter}");

		pending(services, room_id, user_id, MembershipState::Invite, &creator).await?;

		let leave = services.membership.leave_via_remote(RemoteLeave {
			user_id,
			room_id,
			reason: None,
			member: None,
			through: Through::Withdrawal,
			limit: Duration::from_secs(3),
		});

		within(Duration::from_secs(10), leave, "the invite outlasted the limit").await??;

		let left = services
			.state_cache
			.is_left(user_id, room_id)
			.await;

		assert!(left, "the invite remains");
	}

	for (listener, server) in [&alone, &first, &second] {
		assert!(listener.accept().is_ok(), "{server} was not asked");
	}

	Ok(())
}

/// Listens at a server that never answers.
///
/// The listener does not block, so a connection it accepts is one already made.
fn silent() -> Result<(TcpListener, OwnedServerName)> {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let server = OwnedServerName::try_from(listener.local_addr()?.to_string())?;

	listener.set_nonblocking(true)?;

	Ok((listener, server))
}

/// Withdrawing a knock on a room this server is in stays local.
///
/// The knock's summary names a remote sender, which a remote withdrawal would
/// ask.
#[tokio::test]
async fn withdrawing_a_knock_in_a_resident_room_stays_local() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let room_id = room_id!("!resident:localhost");
	let user_id = user_id!("@alice:localhost");
	let joined = user_id!("@bob:localhost");
	let count = services.globals.next_count();

	state_cache
		.update_membership(membership_update(room_id, joined, MembershipState::Join, *count))
		.await?;

	drop(count);

	assert!(state_cache.resident(room_id).await, "not resident");

	pending(services, room_id, user_id, MembershipState::Knock, "@creator:127.0.0.1:3").await?;
	leave(services, room_id, user_id).await?;

	assert!(!asked(services, "127.0.0.1:3").await?, "a remote was asked");
	assert!(state_cache.is_left(user_id, room_id).await, "the room is not left");

	Ok(())
}

/// A knock withdrawal whose remote exchange fails clears the knock here with no
/// event, recording the departure, its forced forget and the room's counts.
#[tokio::test]
async fn a_failed_remote_withdrawal_records_the_departure_and_its_forget() -> Result {
	let config = loopback().merge(("rooms.forget_forced_upon_leave", true));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let room_id = room_id!("!withdrawn:127.0.0.1:4");
	let user_id = user_id!("@alice:localhost");

	pending(services, room_id, user_id, MembershipState::Knock, "@creator:127.0.0.1:4").await?;
	leave(services, room_id, user_id).await?;

	assert!(asked(services, "127.0.0.1:4").await?, "the room was not asked");
	departed_and_forgotten(services, room_id, user_id).await?;

	assert_eq!(state_cache.room_knocked_count(room_id).await?, 0, "the knock still counted");

	Ok(())
}

/// A leave of a room whose state holds no member event for the user, while the
/// state cache still lists them as joined, clears the stale membership with no
/// event, keeping the departure, its forced forget and the room's counts.
#[tokio::test]
async fn a_stale_resident_membership_clears_without_an_event() -> Result {
	let config = Figment::new().merge(("rooms.forget_forced_upon_leave", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let state_cache = &services.state_cache;
	let room_id = room_id!("!stale:localhost");
	let user_id = user_id!("@alice:localhost");

	for member in [user_id!("@bob:localhost"), user_id] {
		let count = services.globals.next_count();

		state_cache
			.update_membership(membership_update(room_id, member, MembershipState::Join, *count))
			.await?;
	}

	leave(services, room_id, user_id).await?;

	departed_and_forgotten(services, room_id, user_id).await?;

	assert_eq!(state_cache.room_joined_count(room_id).await?, 1, "the stale join still counted");

	Ok(())
}

/// While this server is in the room, its leave passes over a server known to be
/// down.
///
/// The one in backoff listens, so asking it would leave a connection waiting.
#[tokio::test]
async fn a_residents_leave_passes_over_a_server_in_backoff() -> Result {
	let Some(fixture) = fixture(loopback()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!resident:localhost");
	let user_id = user_id!("@alice:localhost");
	let (listener, backed_off) = backed_off(services)?;
	let member = UserId::parse(format!("@bob:{backed_off}"))?;

	for joined in [user_id, &member, user_id!("@carol:127.0.0.1:2")] {
		set_membership(services, room_id, joined, MembershipState::Join).await?;
	}

	leave_now(services, room_id, user_id).await?;

	let connected = listener.accept().is_ok();

	assert!(asked(services, "127.0.0.1:2").await?, "the other server was not asked");
	assert!(!connected, "the server in backoff was asked");

	Ok(())
}

fn backed_off(services: &Services) -> Result<(TcpListener, OwnedServerName)> {
	let (listener, server) = silent()?;

	services
		.federation
		.record_failure(&server, Classification::Permanent);

	Ok((listener, server))
}

/// Leaves through another server although this one is in the room.
///
/// Deleting the room asks for this, since it would destroy a leave queued here.
async fn leave_now(services: &Services, room_id: &RoomId, user_id: &UserId) -> Result {
	let remote_leave_now = true;

	leave_with(services, room_id, user_id, remote_leave_now).await
}

/// While this server is in the room, its leave asks the one other member's
/// server though it is in backoff.
///
/// The server named by the room's ID is up but has left the room, so it could
/// not take the leave and must not displace the one that can.
#[tokio::test]
async fn a_residents_leave_asks_no_server_that_left() -> Result {
	let config = loopback().merge(("network.http.conn_timeout", 1));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!founded:127.0.0.1:2");
	let user_id = user_id!("@alice:localhost");
	let (listener, backed_off) = backed_off(services)?;
	let member = UserId::parse(format!("@bob:{backed_off}"))?;

	for joined in [user_id, &member] {
		set_membership(services, room_id, joined, MembershipState::Join).await?;
	}

	leave_now(services, room_id, user_id).await?;

	assert!(listener.accept().is_ok(), "the member's server was not asked");
	assert!(!asked(services, "127.0.0.1:2").await?, "a server that left was asked");

	Ok(())
}

/// Rejecting an invite asks a server in backoff as well.
///
/// A reachable server may know nothing of the invite, so the one in backoff may
/// be the only one able to withdraw it.
#[tokio::test]
async fn rejecting_a_remote_invite_asks_a_server_in_backoff() -> Result {
	let config = loopback().merge(("network.http.conn_timeout", 1));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!invite:127.0.0.1:2");
	let user_id = user_id!("@alice:localhost");
	let (listener, backed_off) = backed_off(services)?;
	let creator = format!("@creator:{backed_off}");

	pending(services, room_id, user_id, MembershipState::Invite, &creator).await?;
	leave(services, room_id, user_id).await?;

	assert!(asked(services, "127.0.0.1:2").await?, "the room's server was not asked");
	assert!(listener.accept().is_ok(), "the inviter's server was not asked");

	Ok(())
}

/// Asserts a local departure was recorded with no member event in the room's
/// state and, under a forced forget, the room forgotten.
///
/// An eventless leave still records the departure and honours a forced forget,
/// as a leave event's would.
async fn departed_and_forgotten(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
) -> Result {
	let state_cache = &services.state_cache;

	assert!(state_cache.is_forgotten(user_id, room_id).await?, "the forced forget is lost");

	let departed = state_cache
		.get_departure_count(room_id, user_id)
		.await?;

	assert_ne!(departed, 0, "no departure");

	let member = services
		.state_accessor
		.room_state_get_content::<RoomMemberEventContent>(
			room_id,
			&StateEventType::RoomMember,
			user_id.as_str(),
		)
		.await;

	assert!(member.is_err(), "the departure appended a member event");

	Ok(())
}

/// Records a knock or an invite the way one from a remote server arrives.
///
/// Only the room's summary is stored, with no room state and no change to the
/// room's servers.
async fn pending(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	membership: MembershipState,
	creator: &str,
) -> Result {
	let create = json!({
		"type": "m.room.create", "state_key": "", "sender": creator,
		"content": { "room_version": "11" },
	});

	let summary = vec![Raw::new(&create).map(Raw::cast_unchecked)?];
	let count = services.globals.next_count();

	services
		.state_cache
		.update_membership(MembershipUpdate {
			last_state: Some(summary),
			update_joined_count: false,
			..membership_update(room_id, user_id, membership, *count)
		})
		.await
}

async fn leave(services: &Services, room_id: &RoomId, user_id: &UserId) -> Result {
	let remote_leave_now = false;

	leave_with(services, room_id, user_id, remote_leave_now).await
}

async fn leave_with(
	services: &Services,
	room_id: &RoomId,
	user_id: &UserId,
	remote_leave_now: bool,
) -> Result {
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.membership
		.leave(user_id, room_id, None, remote_leave_now, &state_lock)
		.await
}
