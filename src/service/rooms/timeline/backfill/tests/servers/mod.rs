//! Which servers a room's history is asked of.
//!
//! Each test names the room's other members by server and compares the servers
//! chosen.

use ruma::{
	CanonicalJsonObject, RoomId, ServerName, UserId, events::room::member::MembershipState,
	room_id, serde::Raw,
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::pdu::PduBuilder;

use crate::{
	Services,
	federation::{Candidates, Classification},
	test_utils::{alice, fixture, invite_only, set_membership},
};

const MEMBER: &str = "member.example";

const TRUSTED: &str = "trusted.example";

const BOTH: [(&str, &str); 2] = [(MEMBER, "join"), (TRUSTED, "join")];

/// With no usual server in the room, its joined members' servers are asked.
///
/// This server never is, nor one whose user left.
#[tokio::test]
async fn members_servers_stand_in_for_absent_usual_ones() -> Result {
	let members = [(MEMBER, "join"), ("left.example", "leave")];
	let Some(asked) = asked_of(&members, |_| ()).await? else {
		return Ok(());
	};

	assert_eq!(asked, expected(&[MEMBER])?);

	Ok(())
}

/// One usual server that can be tried keeps the other members' servers out.
///
/// Any server asked could end the room's history early here.
#[tokio::test]
async fn a_usual_server_is_asked_alone() -> Result {
	let Some(asked) = asked_of(&BOTH, |_| ()).await? else {
		return Ok(());
	};

	assert_eq!(asked, expected(&[TRUSTED])?);

	Ok(())
}

#[tokio::test]
async fn members_servers_follow_a_backed_off_usual_one() -> Result {
	let back_off = |services: &Services| {
		let trusted = <&ServerName>::try_from(TRUSTED).expect("a server name");

		services
			.federation
			.record_failure(trusted, Classification::Permanent);
	};

	let Some(asked) = asked_of(&BOTH, back_off).await? else {
		return Ok(());
	};

	assert_eq!(asked[0], TRUSTED, "the usual server comes first");
	assert!(asked.iter().any(|server| server == MEMBER), "{asked:?}");

	Ok(())
}

#[tokio::test]
async fn a_forbidden_usual_server_is_passed_over() -> Result {
	let config = trusted_config().merge(("federation.forbidden_remote_server_names", [TRUSTED]));

	let Some(asked) = asked_under(config, &BOTH, |_| ()).await? else {
		return Ok(());
	};

	assert!(asked.iter().any(|server| server == MEMBER), "{asked:?}");
	assert!(asked.iter().all(|server| server != TRUSTED), "{asked:?}");

	Ok(())
}

/// A usual server that may have been missed keeps the other members' servers
/// out.
///
/// Its record cannot be read, which is no sign that it left the room.
#[tokio::test]
async fn an_unreadable_usual_server_lets_nobody_in() -> Result {
	let fail = |services: &Services| services.state_cache.residency.fail();
	let Some(asked) = asked_of(&BOTH, fail).await? else {
		return Ok(());
	};

	assert!(asked.is_empty(), "{asked:?}");

	Ok(())
}

/// Power levels that storage lost keep the other members' servers out.
///
/// The room's state still names the event, so it had admins once.
#[tokio::test]
async fn lost_power_levels_let_nobody_in() -> Result {
	assert_loss_lets_nobody_in("m.room.power_levels").await
}

/// Removes a state event that can name usual servers, in a room with a user of
/// [`MEMBER`].
///
/// The room is asked about before as well, when the event is there and names no
/// other server.
async fn assert_loss_lets_nobody_in(kind: &str) -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!asked:localhost");
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice(), &state_lock).await?;

	let builder = PduBuilder {
		event_type: kind.into(),
		content: Raw::new(&CanonicalJsonObject::new())?,
		state_key: Some("".into()),
		..PduBuilder::default()
	};

	let event_id = services
		.timeline
		.build_and_append_pdu(builder, alice(), room, &state_lock)
		.await?;

	drop(state_lock);
	enter(services, room, MEMBER, "join").await?;

	let before = services.timeline.backfill_candidates(room).await;
	let pdu_id = services.timeline.get_pdu_id(&event_id).await?;

	services.db["pduid_pdu"].remove(&pdu_id);

	let after = services.timeline.backfill_candidates(room).await;

	assert_eq!(before, expected(&[MEMBER])?, "with the event in place");
	assert!(after.is_empty(), "{after:?}");

	Ok(())
}

/// A main alias that storage lost keeps the other members' servers out.
///
/// The alias could name another server.
#[tokio::test]
async fn a_lost_alias_lets_nobody_in() -> Result {
	assert_loss_lets_nobody_in("m.room.canonical_alias").await
}

async fn asked_of(
	members: &[(&str, &str)],
	prepare: impl FnOnce(&Services),
) -> Result<Option<Candidates>> {
	asked_under(trusted_config(), members, prepare).await
}

fn trusted_config() -> Figment {
	Figment::new().merge(("federation.keys.trusted_servers", [TRUSTED]))
}

/// The servers asked for the history of a room Alice made here, whose other
/// members are one user on each server named.
///
/// In the process that only starts the test there is no answer.
async fn asked_under(
	config: Figment,
	members: &[(&str, &str)],
	prepare: impl FnOnce(&Services),
) -> Result<Option<Candidates>> {
	let Some(fixture) = fixture(config).await? else {
		return Ok(None);
	};

	let services = &fixture.services;
	let room = room_id!("!asked:localhost");
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, alice(), &state_lock).await?;
	drop(state_lock);

	for &(server, membership) in members {
		enter(services, room, server, membership).await?;
	}

	prepare(services);

	let asked = services.timeline.backfill_candidates(room).await;

	Ok(Some(asked))
}

async fn enter(services: &Services, room: &RoomId, server: &str, membership: &str) -> Result {
	let user = UserId::parse(format!("@user:{server}"))?;

	set_membership(services, room, &user, MembershipState::Join).await?;
	set_membership(services, room, &user, membership.into()).await
}

fn expected(names: &[&str]) -> Result<Candidates> {
	names
		.iter()
		.map(|&name| ServerName::parse(name).map_err(Into::into))
		.collect()
}
