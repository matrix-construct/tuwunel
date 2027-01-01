use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, RoomId, RoomVersionId, UserId,
	api::error::ErrorKind,
	event_id,
	events::room::{
		join_rules::JoinRule, member::MembershipState, message::RoomMessageEventContent,
	},
	room_id,
	serde::Raw,
	user_id,
};
use serde_json::{Value as JsonValue, from_value, json};
use tuwunel_core::{Result, config::Figment, itertools::Itertools};
use tuwunel_matrix::pdu::{PduBuilder, into_outgoing_federation};

use crate::{
	Services,
	rooms::state_cache::MembershipUpdate,
	test_utils::{
		alice, bob, fixture, leaves, legacy_room, membership_update, receive, signed, with_field,
	},
};

/// The entry for events this server built refuses one sent by another server's
/// user, before it reads or stores anything.
///
/// The room does not exist, so `Forbidden` rather than not-found shows the
/// sender check runs before the create-event read.
#[tokio::test]
async fn a_local_pdu_from_another_server_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let pdu: CanonicalJsonObject = from_value(json!({ "sender": "@mallory:remote.example" }))?;
	let refused = fixture
		.services
		.event_handler
		.handle_local_pdu(room_id!("!room:localhost"), event_id!("$event"), pdu, None)
		.await;

	assert!(
		refused
			.as_ref()
			.is_err_and(|error| matches!(error.kind(), ErrorKind::Forbidden)),
		"{refused:?}"
	);

	Ok(())
}

/// An event of a version 1 room is refused under the ID of an event held in
/// another room.
///
/// The sender names the ID there. The second case fails the unlocked reads of
/// the timeline mapping, so the event passes every other check and the read
/// under its guard finds the row.
#[tokio::test]
async fn an_event_named_as_another_rooms_is_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!legacy:localhost");

	create_room(services, room).await?;

	let held = create_room(services, room_id!("!other:localhost")).await?;
	let origin = services.globals.server_name();

	for unlocked_reads_fail in [false, true] {
		if unlocked_reads_fail {
			services.event_handler.accepted_mapping.fail();
		}

		let event = message_named(services, room, &held).await?;
		let refusal = receive(services, origin, room, event)
			.await
			.expect_err("the event is refused")
			.to_string();

		assert!(
			refusal.ends_with("The event is not in this room."),
			"{unlocked_reads_fail}: {refusal}"
		);
	}

	Ok(())
}

/// Creates a version 1 room that Alice joined, returning its newest event.
///
/// It takes the room's state lock itself, so the caller must not hold it.
#[tracing::instrument(level = "debug", skip_all)]
async fn create_room(services: &Services, room: &RoomId) -> Result<OwnedEventId> {
	let state_lock = services.state.mutex.lock(room).await;
	let (version, rule) = (RoomVersionId::V1, JoinRule::Invite);

	legacy_room(services, room, &version, alice(), rule, &state_lock).await?;

	Ok(leaves(services, room).await.swap_remove(0))
}

/// Signs Alice's message to a version 1 room with the ID it is given.
#[tracing::instrument(level = "debug", skip_all)]
async fn message_named(
	services: &Services,
	room: &RoomId,
	event_id: &EventId,
) -> Result<(OwnedEventId, JsonValue)> {
	let content = RoomMessageEventContent::text_plain("named");
	let state_lock = services.state.mutex.lock(room).await;
	let (_, event) = services
		.timeline
		.create_hash_and_sign_event(PduBuilder::timeline(&content), alice(), room, &state_lock)
		.await?;

	let event = into_outgoing_federation(event, &RoomVersionId::V1);
	let event = with_field(json!(event), "event_id", json!(event_id));

	signed(services, &RoomVersionId::V1, event)
}

/// An invite stored with a stranger's entry ahead of this server's signed copy
/// is withdrawn by its inviter, not by the stranger.
///
/// Invites stored before the federation route sanitised stripped state can look
/// like this, and they record no invite event ID to check a kick against.
#[tokio::test]
async fn a_legacy_invite_is_rescinded_by_its_inviter_alone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!elsewhere:localhost");
	let (alice, bob, mallory) = (alice(), bob(), user_id!("@mallory:localhost"));
	let create = json!({
		"type": "m.room.create", "state_key": "", "sender": bob,
		"content": { "room_version": "11" },
	});

	let state = [create, member(alice, mallory, "invite"), member(alice, bob, "invite")]
		.iter()
		.map(|event| Raw::new(event).map(Raw::cast_unchecked))
		.try_collect()?;

	let count = services.globals.next_count();
	let invite = MembershipUpdate {
		sender: bob,
		last_state: Some(state),
		..membership_update(room_id, alice, MembershipState::Invite, *count)
	};

	services
		.state_cache
		.update_membership(invite)
		.await?;

	drop(count);

	let refused = kick(services, room_id, alice, mallory).await?;
	let honoured = kick(services, room_id, alice, bob).await?;

	assert_eq!(refused, Some(MembershipState::Invite));
	assert_eq!(honoured, Some(MembershipState::Leave));

	Ok(())
}

/// Pushes the sender's kick of a user, returning the user's membership after it.
///
/// The kick names no auth events, as nothing records the invite's event ID for
/// it to be checked against.
#[tracing::instrument(level = "debug", skip_all)]
async fn kick(
	services: &Services,
	room_id: &RoomId,
	user: &UserId,
	sender: &UserId,
) -> Result<Option<MembershipState>> {
	let event = with_field(member(user, sender, "leave"), "room_id", json!(room_id));
	let event = [("prev_events", json!([])), ("auth_events", json!([]))]
		.into_iter()
		.chain([("origin_server_ts", json!(1)), ("depth", json!(1))])
		.fold(event, |event, (key, value)| with_field(event, key, value));

	let (event_id, event) = signed(services, &RoomVersionId::V11, event)?;
	let origin = services.globals.server_name();

	services
		.event_handler
		.handle_pushed_pdu(origin, room_id, &event_id, from_value(event)?)
		.await?;

	let membership = services
		.state_cache
		.user_membership(user, room_id)
		.await;

	Ok(membership)
}

fn member(user: &UserId, sender: &UserId, membership: &str) -> JsonValue {
	json!({
		"type": "m.room.member", "state_key": user, "sender": sender,
		"content": { "membership": membership },
	})
}
