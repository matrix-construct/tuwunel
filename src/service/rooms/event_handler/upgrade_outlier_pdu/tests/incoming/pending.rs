//! MSC1659: a redaction of an event this server does not hold yet applies when
//! the event arrives.
//!
//! Bob created the room, so his redactions apply whoever sent their target.
//! Carol, on his server, may redact his events under the federation rule;
//! Erin, on another server, may not.

use std::sync::Arc;

use ruma::{
	EventId, OwnedEventId, RoomId, RoomVersionId, UserId, event_id, events::StateEventType,
	room_id, server_name, signatures::Verified, user_id,
};
use serde_json::{Value as JsonValue, from_value, json, to_value};
use tuwunel_core::{Result, config::Figment};
use tuwunel_matrix::{Event, PduEvent};

use super::{
	super::candidate_key, SignedEvent, backfill, bob, carol, created, member, message, redaction,
	remote, stored,
};
use crate::{
	Services,
	rooms::timeline::Backfilled,
	test_utils::{
		alice, fixture, pdu_json, readable, receive, remote_key, remote_signed, signed,
		store_outlier, timeline_room, with_field, with_state_key,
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
/// redaction of a message not yet received is soft-failed, so clients do not see
/// it, and leaves a pending row for the message.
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
	assert!(row, "and leaves a pending row");

	Ok(())
}

/// Backfill takes Bob's redaction before the older message it names, newest
/// first, and places the message redacted.
///
/// The redaction leaves a pending row, and the message's write applies it,
/// takes the row and indexes none of the message's words.
#[tokio::test]
async fn a_backfilled_redaction_applies_to_its_backfilled_target() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, origin) = (room_id!("!backfilled:remote.example"), remote());
	let key = remote_key(services, origin)?;
	let sign = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);
	let [create, creator_join, public] = created(&sign, room)?;
	let creator_auth = [&create.0, &creator_join.0];
	let target = sign(message(room, bob(), &public.0, &creator_auth, (4, 4)))?;
	let target_id = target.0.clone();
	let later = sign(redaction(room, bob(), &target_id, &target_id, &creator_auth, (5, 5)))?;
	let later_id = later.0.clone();

	timeline_room(services, room, [create, creator_join, public]).await?;

	let row = || readable(services, PENDING, (room, &target_id, &later_id));

	backfill_newest_first(services, room, [later, target], &row).await?;

	let shortroomid = services.short.get_shortroomid(room).await?;
	let indexed = services.db["tokenids"]
		.count_prefix(&shortroomid)
		.await;

	assert_eq!(redacted_by(services, &target_id).await?, later_id.as_str(), "which it redacts");
	assert!(!row(), "taking the row");
	assert_eq!(indexed, 0, "and indexing none of its words");

	Ok(())
}

/// Erin's backfilled redaction of Bob's older message never applies: she is on
/// another server and has no power over others' events.
///
/// Like any backfilled redaction of an event not yet placed, hers leaves a
/// pending row. When the message arrives, the server refuses her redaction,
/// deletes its pending row and places the message unchanged.
#[tokio::test]
async fn a_backfilled_redaction_from_another_server_stays_refused() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, origin, other) =
		(room_id!("!refused:remote.example"), remote(), server_name!("other.example"));

	let (key, other_key) = (remote_key(services, origin)?, remote_key(services, other)?);
	let sign = |event| remote_signed(origin, &key, &RoomVersionId::V11, event);
	let sign_other = |event| remote_signed(other, &other_key, &RoomVersionId::V11, event);
	let [create, creator_join, public] = created(&sign, room)?;
	let opening = [&create.0, &creator_join.0, &public.0];
	let [joined, target] = joined_with_message((&sign, &sign_other), room, erin(), opening)?;
	let erin_auth = [&create.0, &joined.0];
	let target_id = target.0.clone();
	let later = sign_other(redaction(room, erin(), &target_id, &target_id, &erin_auth, (6, 6)))?;
	let later_id = later.0.clone();

	timeline_room(services, room, [create, creator_join, public, joined]).await?;

	let row = || readable(services, PENDING, (room, &target_id, &later_id));

	backfill_newest_first(services, room, [later, target], &row).await?;

	assert!(redacted_by(services, &target_id).await?.is_null(), "which arrives kept");
	assert!(!row(), "its row gone");

	Ok(())
}

/// Bob's redaction of Carol's join, held from the room's state and not in the
/// timeline, applies to the held copy at once.
///
/// State reads then serve the join without her display name, and its original
/// is retained. The pending row stays, so a whole copy backfilled later is
/// placed redacted as well.
#[tokio::test]
async fn a_redaction_reaches_state_held_outside_the_timeline() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!state:remote.example");
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let creator_auth = [&create.0, &creator_join.0];
	let joined = member(room, carol(), &public.0, &[&create.0, &public.0], (4, 4));
	let content = json!({ "membership": "join", "displayname": "abuse" });
	let joined = sign(with_field(joined, "content", content))?;
	let joined_id = joined.0.clone();
	let later = sign(redaction(room, bob(), &joined_id, &public.0, &creator_auth, (4, 5)))?;
	let later_id = later.0.clone();

	timeline_room(services, room, [create, creator_join, public]).await?;

	let kind = StateEventType::RoomMember;
	let user = carol().as_str();
	let entry = store_outlier(services, &kind, user, &joined_id, held(&joined)).await?;
	let snapshot = services
		.state_compressor
		.save_state_on(Arc::new([entry].into()), None)
		.await?
		.shortstatehash;

	receive(services, remote(), room, later).await?;

	let served = services
		.state_accessor
		.state_get(snapshot, &kind, user)
		.await?;

	let row = || readable(services, PENDING, (room, &joined_id, &later_id));
	let by = redacted_by(services, &joined_id).await?;

	assert_eq!(
		served.get_content_as_value(),
		json!({ "membership": "join" }),
		"served redacted"
	);
	assert_eq!(by, later_id.as_str(), "naming the redaction");
	assert_eq!(original_name(services, &joined_id).await?, "abuse", "keeping its original");
	assert!(row(), "the row waits for the join's placement");

	assert!(matches!(backfill(services, room, joined).await?, Backfilled::Prepended));

	let placed = stored(services, &joined_id).await?;

	assert_eq!(
		placed["content"],
		json!({ "membership": "join" }),
		"a whole copy placed redacted"
	);
	assert_eq!(
		original_name(services, &joined_id).await?,
		"abuse",
		"keeping the original saved"
	);
	assert!(!row(), "taking the row");

	Ok(())
}

/// Signs the opening of a room Bob created, with the signer for his server's
/// later events.
///
/// The signer owns the key, so a test signs its own events in the room with it.
pub(super) fn signed_opening(
	services: &Services,
	room: &RoomId,
) -> Result<(impl Fn(JsonValue) -> Result<SignedEvent> + use<>, [SignedEvent; 3])> {
	let origin = remote();
	let key = remote_key(services, origin)?;
	let sign = move |event| remote_signed(origin, &key, &RoomVersionId::V11, event);
	let opening = created(&sign, room)?;

	Ok((sign, opening))
}

fn held((event_id, event): &SignedEvent) -> JsonValue {
	with_field(event.clone(), "event_id", json!(event_id))
}

async fn original_name(services: &Services, event_id: &EventId) -> Result<JsonValue> {
	let original = services
		.retention
		.get_original_pdu_json(event_id)
		.await?;

	let name = to_value(original)?["content"]["displayname"].clone();

	Ok(name)
}

/// Bob's redaction of his message redacts a held copy of it at once.
///
/// Other servers can fetch a held message by its ID. Its original is retained,
/// and the pending row stays for its placement. A whole copy stored again is
/// redacted as it is stored. A withheld sticky event's candidate row goes, since
/// it is never promoted.
#[tokio::test]
async fn a_redaction_reaches_a_held_message() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!held:remote.example");
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let creator_auth = [&create.0, &creator_join.0];
	let target = sign(message(room, bob(), &public.0, &creator_auth, (4, 4)))?;
	let target_id = target.0.clone();
	let later = sign(redaction(room, bob(), &target_id, &public.0, &creator_auth, (4, 5)))?;
	let later_id = later.0.clone();

	timeline_room(services, room, [create, creator_join, public]).await?;
	services
		.timeline
		.add_pdu_outlier(&target_id, &from_value(held(&target))?);

	let candidate = candidate_key(services, room, &target_id).await?;
	let candidates = &services.db["roomid_softfailedsticky"];

	candidates.insert(&candidate, u64::MAX.to_be_bytes());

	receive(services, remote(), room, later).await?;

	let original = services
		.retention
		.get_original_pdu_json(&target_id)
		.await?;

	assert_eq!(stored(services, &target_id).await?["content"], json!({}), "it loses its text");
	assert_eq!(redacted_by(services, &target_id).await?, later_id.as_str(), "naming it");
	assert_eq!(to_value(original)?["content"]["body"], "hello", "keeping its original");
	assert!(
		readable(services, PENDING, (room, &target_id, &later_id)),
		"the row waits for it"
	);
	assert!(candidates.get_blocking(&candidate).is_err(), "a sticky one is weighed no more");

	let whole = from_value(held(&target))?;

	services
		.timeline
		.add_outlier_unless_accepted(&target_id, &whole)
		.await?;

	assert_eq!(stored(services, &target_id).await?["content"], json!({}), "nor does it return");

	services
		.timeline
		.add_verified_outlier(&target_id, &whole, &Verified::All)
		.await;

	let copy = stored(services, &target_id).await?;

	assert_eq!(copy["content"], json!({}), "nor with a join's state");

	Ok(())
}

/// A held copy that no redaction may touch is left alone, whatever was decided
/// before the copy arrived.
///
/// The permission check passes a powerful sender while the target is missing, so
/// another room's event or a create event can turn up afterwards. The topic and
/// the server ACL are redacted by the same call.
#[tokio::test]
async fn a_redaction_leaves_a_forbidden_held_copy_alone() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, other) = (room_id!("!here:localhost"), room_id!("!there:localhost"));
	let content = json!({ "kept": true });
	let reason = event_id!("$redaction:localhost");
	let reason: PduEvent =
		from_value(pdu_json(reason, room, alice(), "m.room.redaction", &json!({})))?;

	services.db["roomid_version"].insert(room, b"11");

	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	let state_lock = services.state.mutex.lock(room).await;

	for (target, owner, kind, redacted) in [
		(event_id!("$topic:localhost"), room, "m.room.topic", true),
		(event_id!("$foreign:localhost"), other, "m.room.topic", false),
		(event_id!("$create:localhost"), room, "m.room.create", false),
		(event_id!("$acl:localhost"), room, "m.room.server_acl", true),
	] {
		let copy = with_state_key(pdu_json(target, owner, bob(), kind, &content), "");
		let staging = &mut services.obligations.staging(None);

		services
			.timeline
			.add_pdu_outlier(target, &from_value(copy)?);

		services
			.timeline
			.redact_pdu(target, &reason, shortroomid, &state_lock, staging)
			.await?;

		let by = redacted_by(services, target).await?;

		assert_eq!(!by.is_null(), redacted, "{target}");
	}

	Ok(())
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
pub(super) async fn redacted_by(services: &Services, event_id: &EventId) -> Result<JsonValue> {
	let stored = stored(services, event_id).await?;
	let redaction = stored["unsigned"]["redacted_because"]["event_id"].clone();

	Ok(redaction)
}

/// Backfills a redaction, then the older message it names, as newest-first
/// ingestion takes them.
///
/// Each is prepended, and the redaction's pending `row` waits between the two.
async fn backfill_newest_first(
	services: &Services,
	room: &RoomId,
	[later, target]: [SignedEvent; 2],
	row: &(dyn Fn() -> bool + Sync),
) -> Result {
	assert!(matches!(backfill(services, room, later).await?, Backfilled::Prepended));
	assert!(row(), "the redaction waits for the message");
	assert!(matches!(backfill(services, room, target).await?, Backfilled::Prepended));

	Ok(())
}

pub(super) fn erin() -> &'static UserId { user_id!("@erin:other.example") }
