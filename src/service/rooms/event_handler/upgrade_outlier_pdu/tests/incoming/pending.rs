//! MSC1659: a redaction of an event this server does not hold yet applies when
//! the event arrives.
//!
//! Bob created the room, so his redactions apply whoever sent their target.
//! Carol, on his server, may redact his events under the federation rule.

use ruma::{EventId, OwnedEventId, RoomId, RoomVersionId, UserId, room_id};
use serde_json::{Value as JsonValue, json, to_value};
use tuwunel_core::{Result, config::Figment};

use super::{SignedEvent, bob, carol, created, member, message, redaction, remote};
use crate::{
	Services,
	test_utils::{
		alice, fixture, readable, receive, remote_key, remote_signed, signed, timeline_room,
	},
};

const PENDING: &str = "pendingredactions";
const RECORDS: &str = "useridcount_notification";

/// Bob's redaction of his message, received before the message, applies as
/// the message arrives.
///
/// The message is placed redacted with its original retained, its pending row
/// goes, and it notifies Alice of nothing. Bob's next message notifies her, so
/// the redacted one is not passed over by her rules.
#[tokio::test]
async fn a_redaction_held_for_its_target_applies_on_arrival() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, origin) = (room_id!("!pending:remote.example"), remote());
	let key = remote_key(services, origin)?;
	let sign = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);

	services
		.users
		.create(alice(), Some("password"), None)
		.await?;

	let [create, creator_join, public] = created(&sign, room)?;
	let create_id = &create.0;
	let creator_auth = [create_id, &creator_join.0];
	let joined = member(room, alice(), &public.0, &[create_id, &public.0], (4, 4));
	let joined = signed(services, &RoomVersionId::V11, joined)?;
	let joined_id = joined.0.clone();
	let target = sign(message(room, bob(), &joined_id, &creator_auth, (5, 5)))?;
	let target_id = target.0.clone();
	let early = sign(redaction(room, bob(), &target_id, &joined_id, &creator_auth, (5, 6)))?;
	let early_id = early.0.clone();
	let next = sign(message(room, bob(), &target_id, &creator_auth, (6, 7)))?;

	timeline_room(services, room, [create, creator_join, public, joined]).await?;
	receive(services, origin, room, early).await?;

	let pending = || readable(services, PENDING, (room, &target_id, &early_id));

	assert!(pending(), "the redaction waits for its target");

	receive(services, origin, room, target).await?;

	let count = services
		.timeline
		.get_pdu_count(&target_id)
		.await?
		.into_unsigned();

	let placed = stored(services, &target_id).await?;
	let original = services
		.retention
		.get_original_pdu_json(&target_id)
		.await?;

	let notification_count = || services.pusher.notification_count(alice(), room);

	assert_eq!(
		placed["unsigned"]["redacted_because"]["event_id"],
		early_id.as_str(),
		"the message is placed redacted by it"
	);

	assert_eq!(placed["content"], json!({}), "without its content");
	assert_eq!(to_value(original)?["content"]["body"], "hello", "keeping its original");
	assert!(!pending(), "the pending row goes");
	assert!(!readable(services, RECORDS, (alice(), count)), "Alice has no record of it");
	assert_eq!(notification_count().await, 0, "nor a count");

	receive(services, origin, room, next).await?;

	assert_eq!(notification_count().await, 1, "Bob's next message counts");

	Ok(())
}

/// Carol's redaction of Bob's message applies at once while the message is
/// held, and is withheld while it is not.
///
/// Carol has no power over others' events, so only the federation rule lets her
/// redact Bob's, and only the message itself can show that rule is met. Her
/// redaction of a message not yet received is soft-failed, so clients never see
/// it, and leaves no pending row.
#[tokio::test]
async fn a_same_server_redaction_applies_only_to_a_held_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, origin) = (room_id!("!accepted:remote.example"), remote());
	let key = remote_key(services, origin)?;
	let sign = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);
	let [create, creator_join, public] = created(&sign, room)?;
	let opening = [&create.0, &creator_join.0, &public.0];
	let [joined, held] = joined_with_message((&sign, &sign), room, carol(), opening)?;
	let create_id = &create.0;
	let creator_auth = [create_id, &creator_join.0];
	let carol_auth = [create_id, &joined.0];
	let held_id = held.0.clone();
	let of_held = sign(redaction(room, carol(), &held_id, &held_id, &carol_auth, (6, 6)))?;
	let of_held_id = of_held.0.clone();
	let unknown_id = sign(message(room, bob(), &of_held_id, &creator_auth, (7, 7)))?.0;
	let early = sign(redaction(room, carol(), &unknown_id, &of_held_id, &carol_auth, (7, 8)))?;
	let early_id = early.0.clone();

	timeline_room(services, room, [create, creator_join, public, joined]).await?;
	receive(services, origin, room, held).await?;
	receive(services, origin, room, of_held).await?;

	assert_eq!(redacted_by(services, &held_id).await?, of_held_id.as_str(), "a held message");

	receive(services, origin, room, early).await?;

	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&early_id)
		.await?;

	let row = readable(services, PENDING, (room, &unknown_id, &early_id));

	assert!(soft_failed, "one of a message not yet received is withheld");
	assert!(!row, "and leaves no pending row");

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stored(services: &Services, event_id: &EventId) -> Result<JsonValue> {
	let json = services.timeline.get_pdu_json(event_id).await?;

	Ok(to_value(json)?)
}

/// Signs `joiner`'s join after the room's public join rules, then Bob's message
/// after that join.
///
/// `sign` signs Bob's message and `sign_joiner` the join, each as its sender's
/// server would.
fn joined_with_message<Sign, SignJoiner>(
	(sign, sign_joiner): (&Sign, &SignJoiner),
	room: &RoomId,
	joiner: &UserId,
	[create, creator_join, public]: [&OwnedEventId; 3],
) -> Result<[SignedEvent; 2]>
where
	Sign: Fn(JsonValue) -> Result<SignedEvent>,
	SignJoiner: Fn(JsonValue) -> Result<SignedEvent>,
{
	let joined = sign_joiner(member(room, joiner, public, &[create, public], (4, 4)))?;
	let message = sign(message(room, bob(), &joined.0, &[create, creator_join], (5, 5)))?;

	Ok([joined, message])
}

/// The event ID an event's stored row records as its redaction.
///
/// JSON null when the row records none: the event is not redacted.
#[tracing::instrument(level = "debug", skip_all)]
async fn redacted_by(services: &Services, event_id: &EventId) -> Result<JsonValue> {
	let stored = stored(services, event_id).await?;
	let redaction = stored["unsigned"]["redacted_because"]["event_id"].clone();

	Ok(redaction)
}
