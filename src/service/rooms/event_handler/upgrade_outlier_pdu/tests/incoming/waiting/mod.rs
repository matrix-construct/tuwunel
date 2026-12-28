//! MSC1659: a redaction received before the event it names waits for it.
//!
//! Bob created the room, so his redactions apply whoever sent their target.
//! Carol, on his server, may redact his events under the federation rule, which
//! only the event itself can show. Erin, on another server, may not.

mod held;
mod late;
mod released;
mod weighed;

use ruma::{EventId, OwnedEventId, RoomId, RoomVersionId, UserId, event_id, room_id};
use serde_json::from_value;
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_matrix::{PduEvent, room_version::rules as room_version_rules};

use super::{
	SignedEvent, bob, carol, member, message,
	pending::{redacted_by, signed_opening},
	redaction, remote, stored,
};
use crate::{
	Services,
	test_utils::{fixture, readable, receive, remote_key, remote_signed, timeline_room},
};

const PENDING: &str = "pendingredactions";

/// Bob's message and a redaction of it, both signed and not yet received.
///
/// Both follow the same join, so either can arrive first.
struct Early {
	target: SignedEvent,
	redaction: SignedEvent,
}

/// A storage fault that passes keeps the message out until it is over, rather
/// than lose the redaction waiting for it.
///
/// The message's write deletes the pending row, so a redaction passed over for
/// the fault would never apply.
#[tokio::test]
async fn a_passing_read_fault_keeps_the_pending_row() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!fault:remote.example");
	let Early { target, redaction } = early(services, room, bob()).await?;
	let (target_id, redaction_id) = (target.0.clone(), redaction.0.clone());
	let row = || pending(services, room, [&target_id, &redaction_id]);

	receive(services, remote(), room, redaction).await?;
	services.timeline.pending_reason.fail();

	receive(services, remote(), room, target.clone())
		.await
		.expect_err("the message is refused for the fault");

	let rules = room_version_rules(&RoomVersionId::V11)?;
	let event = from_value(target.1.clone())?;
	let (pdu, json) = PduEvent::from_object_federation(room, &target_id, event, &rules)?;

	assert!(!placed(services, &target_id).await?, "the message stays out");
	assert!(row(), "and the redaction waits on");

	let placement = services
		.timeline
		.redaction_on_arrival(&pdu, json)
		.await;

	assert!(placement.is_err(), "its placement alone refuses as well");

	services.timeline.pending_reason.recover();
	services
		.event_handler
		.clear_delivery_backoff(&target_id)
		.await;

	receive(services, remote(), room, target).await?;

	assert!(placed(services, &target_id).await?, "offered again, the message is placed");
	assert_eq!(redacted_by(services, &target_id).await?, redaction_id.as_str(), "redacted");
	assert!(!row(), "taking the row");

	Ok(())
}

/// A pending redaction that is missing or does not decode never applies.
///
/// No retry would mend it, so the message is placed whole and both rows go.
#[tokio::test]
async fn an_undecodable_redaction_is_passed_over() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!damaged:remote.example");
	let Early { target, .. } = early(services, room, bob()).await?;
	let target_id = target.0.clone();
	let damaged = event_id!("$damaged:remote.example");
	let missing = event_id!("$missing:remote.example");
	let row = |reason: &EventId| pending(services, room, [&target_id, reason]);

	services.db["eventid_outlierpdu"].insert(damaged, b"{");

	for reason in [damaged, missing] {
		services.db[PENDING].put_raw((room, &target_id, reason), []);
	}

	receive(services, remote(), room, target).await?;

	let copy = stored(services, &target_id).await?;

	assert!(placed(services, &target_id).await?, "the message is placed");
	assert_eq!(copy["content"]["body"], "hello", "whole");
	assert!(!row(damaged) && !row(missing), "and both rows go");

	Ok(())
}

/// Lays down a public room Bob created, and signs his message there with
/// `redactor`'s redaction of it.
///
/// Carol or, for a redaction of hers, Erin joined the room. Both events follow
/// that join, and each is signed by its sender's server.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%room,
	),
)]
async fn early(services: &Services, room: &RoomId, redactor: &UserId) -> Result<Early> {
	let (sign, [create, creator_join, public]) = signed_opening(services, room)?;
	let by_creator = redactor == bob();
	let joiner = if by_creator { carol() } else { redactor };
	let origin = joiner.server_name();
	let key = origin
		.ne(remote())
		.then(|| remote_key(services, origin))
		.transpose()?;

	let sign_joiner = |event| match &key {
		| Some(key) => remote_signed(origin, key, &RoomVersionId::V11, event),
		| None => sign(event),
	};

	let joined = member(room, joiner, &public.0, &[&create.0, &public.0], (4, 4));
	let joined = sign_joiner(joined)?;
	let creator_auth = [&create.0, &creator_join.0];
	let joiner_auth = [&create.0, &joined.0];
	let auth = if by_creator { creator_auth } else { joiner_auth };
	let target = sign(message(room, bob(), &joined.0, &creator_auth, (5, 5)))?;
	let redaction = redaction(room, redactor, &target.0, &joined.0, &auth, (5, 6));
	let redaction = sign_joiner(redaction)?;

	timeline_room(services, room, [create, creator_join, public, joined]).await?;

	Ok(Early { target, redaction })
}

/// Signs Carol's redaction of `first`, an event of hers, beside it on the same
/// branch.
fn redaction_of(
	services: &Services,
	room: &RoomId,
	(first_id, first): &SignedEvent,
) -> Result<SignedEvent> {
	let (sign, _) = signed_opening(services, room)?;
	let auth: [OwnedEventId; 2] = from_value(first["auth_events"].clone())?;
	let prev: OwnedEventId = from_value(first["prev_events"][0].clone())?;

	sign(redaction(room, carol(), first_id, &prev, &auth.each_ref(), (5, 7)))
}

/// Whether the redaction is waiting for its target.
///
/// The IDs are the target's and then the redaction's.
fn pending(services: &Services, room: &RoomId, [target, redaction]: [&EventId; 2]) -> bool {
	readable(services, PENDING, (room, target, redaction))
}

#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%event_id,
	),
)]
async fn soft_failed(services: &Services, event_id: &EventId) -> Result<bool> {
	services
		.pdu_metadata
		.is_event_soft_failed(event_id)
		.await
}

#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%event_id,
	),
)]
async fn placed(services: &Services, event_id: &EventId) -> Result<bool> {
	let pdu_id = services
		.timeline
		.get_pdu_id(event_id)
		.await
		.present()?;

	Ok(pdu_id.is_some())
}
