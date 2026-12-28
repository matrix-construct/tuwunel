//! A soft-failed redaction leaves a pending row when its event is missing.
//!
//! It waits only when nothing but that event holds it back.

use ruma::{
	EventId, OwnedEventId, RoomId,
	events::room::member::MembershipState,
	room_id,
	serde::{Base64, base64::Standard},
};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{keyval::KeyBuf, serialize_key};

use super::{
	super::{
		MemberEvent, SignedEvent, bob, carol, member_event,
		pending::{erin, signed_opening},
		remote,
	},
	Early, PENDING, early, pending, soft_failed,
};
use crate::{
	Services,
	test_utils::{fixture, one_write, receive, set_membership},
};

/// Carol's redaction of a message not yet received commits its soft-fail marker
/// and its pending row in one write.
///
/// A crash between two writes would leave it soft-failed with nothing to weigh
/// it again.
#[tokio::test]
async fn a_waiting_redaction_commits_its_row_with_its_marker() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!onewrite:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let redaction_id = redaction.0.clone();
	let row = serialize_key((room, &*target.0, &*redaction_id))?;
	let rows = [
		("softfailedeventids", KeyBuf::from_slice(redaction_id.as_bytes())),
		(PENDING, row.clone()),
	];

	let received = async {
		receive(services, remote(), room, redaction)
			.await
			.map(drop)
	};

	let seen = one_write(services, &rows, received, move |services| {
		let present = |map: &str, key: &[u8]| services.db[map].get_blocking(key).is_ok();

		present("softfailedeventids", redaction_id.as_bytes()) && present(PENDING, &row)
	})
	.await?;

	assert_eq!(seen, [Some(true); 2], "the marker or the row outside one write");

	Ok(())
}

/// Erin's redaction of a message this server holds is refused for good, so it
/// leaves no pending row.
///
/// The message shows that she is on another server than its sender.
#[tokio::test]
async fn a_refused_redaction_leaves_no_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!heldtarget:remote.example");
	let Early { target, redaction } = early(services, room, erin()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

	receive(services, remote(), room, target).await?;
	receive(services, erin().server_name(), room, redaction).await?;

	assert_waits_for_nothing(services, room, [&target_id, &redaction_id]).await
}

/// A redaction the room's state refuses leaves no pending row, though its event
/// is absent as well.
///
/// Bob banned Carol, and her redaction follows her join on a branch without the
/// ban.
#[tokio::test]
async fn a_redaction_the_room_refuses_leaves_no_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!banned:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0, redaction.0.clone());
	let ban = banned(services, room, &redaction.1)?;

	assert!(
		receive(services, remote(), room, ban)
			.await?
			.is_some(),
		"the ban is placed"
	);

	receive(services, remote(), room, redaction).await?;

	assert_waits_for_nothing(services, room, [&target_id, &redaction_id]).await
}

/// A redaction the room's policy server gives no verdict on leaves no pending
/// row, though its event is absent as well.
///
/// Waiting for the event alone, it would otherwise apply without the server's
/// leave. The policy server is Erin's, which this server may not contact.
#[tokio::test]
async fn a_redaction_without_a_policy_verdict_leaves_no_row() -> Result {
	let config =
		Figment::new().merge(("federation.forbidden_remote_server_names", [r"^other\.example$"]));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!policy:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0, redaction.0.clone());
	let policy = policy(services, room, &redaction.1)?;

	set_membership(services, room, erin(), MembershipState::Join).await?;

	assert!(
		receive(services, remote(), room, policy)
			.await?
			.is_some(),
		"the policy is placed"
	);

	receive(services, remote(), room, redaction).await?;

	assert_waits_for_nothing(services, room, [&target_id, &redaction_id]).await
}

/// Offering a soft-failed redaction again creates its missing pending row.
///
/// An older release stored the marker alone, as this one does while the room's
/// policy server gives no verdict.
#[tokio::test]
async fn a_marked_redaction_waits_when_offered_again() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!marked:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0, redaction.0.clone());

	services
		.pdu_metadata
		.mark_event_soft_failed(&redaction_id);

	receive(services, remote(), room, redaction).await?;

	assert!(soft_failed(services, &redaction_id).await?, "it stays soft-failed");
	assert!(
		pending(services, room, [&target_id, &redaction_id]),
		"and waits for the message"
	);

	Ok(())
}

/// A storage fault over the message a redaction names is an error, not the
/// message's absence.
///
/// Read as absence, it would leave a held message's redaction waiting for an
/// arrival that never comes.
#[tokio::test]
async fn a_read_fault_is_no_absence() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!hidden:remote.example");
	let Early { target, redaction } = early(services, room, carol()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());

	receive(services, remote(), room, target).await?;
	services.event_handler.weighed_target.fail();

	receive(services, remote(), room, redaction)
		.await
		.expect_err("the redaction is refused for the fault");

	assert!(!soft_failed(services, &redaction_id).await?, "it is not soft-failed");
	assert!(!pending(services, room, [&target_id, &redaction_id]), "nor left waiting");

	Ok(())
}

/// Asserts that a soft-failed redaction has no pending row.
///
/// The arrival of its event would then not bring it back.
async fn assert_waits_for_nothing(
	services: &Services,
	room: &RoomId,
	[target_id, redaction_id]: [&EventId; 2],
) -> Result {
	assert!(soft_failed(services, redaction_id).await?, "the redaction is soft-failed");
	assert!(!pending(services, room, [target_id, redaction_id]), "and waits for nothing");

	Ok(())
}

/// Signs Bob's ban of Carol after her join.
///
/// Her `redaction` cites the join as the event it follows, so the ban and the
/// redaction stand on two branches.
fn banned(services: &Services, room: &RoomId, redaction: &JsonValue) -> Result<SignedEvent> {
	let (sign, [create, creator_join, _]) = signed_opening(services, room)?;
	let joined: OwnedEventId = from_value(redaction["prev_events"][0].clone())?;

	sign(member_event(MemberEvent {
		room,
		sender: bob(),
		target: carol(),
		membership: "ban",
		prev: &joined,
		auth: &[&create.0, &creator_join.0, &joined],
		depth: 5,
		ts: 5,
	}))
}

/// Signs Bob's choice of Erin's server as the room's policy server.
///
/// It follows the event Carol's `redaction` follows, so the redaction neither
/// cites nor needs it and only the room's current state brings it to bear.
pub(super) fn policy(
	services: &Services,
	room: &RoomId,
	redaction: &JsonValue,
) -> Result<SignedEvent> {
	let (sign, [create, creator_join, _]) = signed_opening(services, room)?;
	let public_key = Base64::<Standard>::new(vec![1; 32]);
	let content = json!({
		"via": erin().server_name(),
		"public_keys": { "ed25519": public_key },
	});

	sign(json!({
		"type": "m.room.policy",
		"state_key": "",
		"content": content,
		"room_id": room,
		"sender": bob(),
		"origin_server_ts": 5,
		"depth": 5,
		"prev_events": redaction["prev_events"],
		"auth_events": [create.0, creator_join.0],
	}))
}
