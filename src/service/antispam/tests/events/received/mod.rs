//! Events other servers' users send are asked about after the policy check,
//! whether received live or by backfill.
//!
//! Redactions, power events and this server's own events coming back from
//! another server never are, and a refused event is soft-failed or withheld
//! rather than answered.

use std::sync::atomic::Ordering;

use futures::future::join;
use ruma::{
	OwnedEventId, RoomId, UserId, event_id, events::TimelineEventType, room_id,
	signatures::Ed25519KeyPair, user_id,
};
use serde_json::{Value as JsonValue, from_value, json};
use tokio::{net::TcpListener, time::timeout};
use tuwunel_core::{Result, config::antispam::Callback, utils::result::NotFound};
use tuwunel_matrix::PduEvent;

use super::{
	EVENT_CHECK, FAILED, OK, QUIET, Recorded, RemoteRoom, SPAM, SignedEvent, answered,
	asked_event, backfill, bob, checking, closed, only, receiver, remote, remote_message,
	remote_room, serving, with,
};
use crate::{
	Services,
	rooms::timeline::Backfilled,
	test_utils::{alice, pdu_json, receive, with_state_key},
};

const DENY: &str = "HTTP/1.1 403 Forbidden";

/// A received event is asked about, and a deny soft-fails it.
///
/// An allow or an open fault accepts the event. A denied one is asked again
/// when it is offered again, staying withheld on a second deny and accepted
/// once allowed.
#[tokio::test]
async fn a_received_event_is_asked_and_a_refusal_soft_fails_it() -> Result {
	let Some((listener, fixture)) = serving(checking).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!received:remote.example");
	let (key, auth) = joined_room(services, &listener, room).await?;
	let allowed = remote_message(&key, room, &auth, "allowed")?;
	let denied = remote_message(&key, room, &auth, "denied")?;
	let unanswered = remote_message(&key, room, &auth, "unanswered")?;
	let (allowed_id, denied_id) = (allowed.0.clone(), denied.0.clone());
	let deliver = async |event: SignedEvent, status: &str, body: &str| {
		offer(services, &listener, room, event, (status, body)).await
	};

	// Clearing the backoff stands in for its retry window passing.
	let reoffer = async |status: &str, body: &str| {
		services
			.event_handler
			.clear_delivery_backoff(&denied_id)
			.await;

		deliver(denied.clone(), status, body).await
	};

	let (accepted, recorded) = deliver(allowed, OK, "{}").await?;
	let event = asked_event(&recorded);

	assert!(accepted, "an allowed event is accepted");
	assert_eq!(recorded.line, "POST /a/check_event_for_spam HTTP/1.1");
	assert_eq!(event["event_id"], json!(allowed_id));
	assert_eq!(event["sender"], json!(bob()));

	let (placed, _) = deliver(denied.clone(), DENY, SPAM).await?;
	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&denied_id)
		.await?;

	let stored = services.timeline.get_pdu_id(&denied_id).await;

	assert!(!placed, "a denied event is not placed");
	assert!(soft_failed, "it is soft-failed");
	assert!(stored.is_missing(), "and stays off the timeline");

	let (placed, _) = reoffer(DENY, SPAM).await?;

	assert!(!placed, "denied again, it stays withheld");

	let (placed, _) = reoffer(OK, "{}").await?;

	assert!(placed, "allowed, it is accepted");

	// Last, since a fault backs the receiver off.
	let (admitted, _) = deliver(unanswered, FAILED, "{}").await?;

	assert!(admitted, "an open fault admits the event");

	Ok(())
}

/// Creates a remote room and receives its creator's join, which the receiver
/// allows.
///
/// Bob's messages are authorized by his join, so it must be accepted before
/// any of them is offered.
async fn joined_room(
	services: &Services,
	listener: &TcpListener,
	room: &RoomId,
) -> Result<(Ed25519KeyPair, [OwnedEventId; 2])> {
	let RemoteRoom { key, auth, join: creator } = remote_room(services, room).await?;
	let (joined, _) = offer(services, listener, room, creator, (OK, "{}")).await?;

	assert!(joined, "the creator's join is accepted");

	Ok((key, auth))
}

/// Offers a remote event while the receiver answers with `status` and `body`.
///
/// Returns whether the event was placed, with the request the receiver read.
async fn offer(
	services: &Services,
	listener: &TcpListener,
	room: &RoomId,
	event: SignedEvent,
	(status, body): (&str, &str),
) -> Result<(bool, Recorded)> {
	let offered = receive(services, remote(), room, event);
	let (handled, recorded) = join(offered, answered(listener, status, body)).await;

	Ok((handled?.is_some(), recorded))
}

/// A receiver failing closed soft-fails an event it cannot answer for.
///
/// Unlike a deny, the receiver never judged the event, so only its configured
/// `fail_open` decides.
#[tokio::test]
async fn a_closed_fault_soft_fails_a_received_event() -> Result {
	let Some((listener, fixture)) = serving(closed).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!closed:remote.example");
	let (key, auth) = joined_room(services, &listener, room).await?;
	let message = remote_message(&key, room, &auth, "closed")?;
	let message_id = message.0.clone();
	let (placed, _) = offer(services, &listener, room, message, (FAILED, "{}")).await?;
	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&message_id)
		.await?;

	assert!(!placed, "the event is not placed");
	assert!(soft_failed, "it is soft-failed");

	Ok(())
}

/// Received redactions, power events and this server's own events are never
/// asked about, nor are sent redactions and power events.
///
/// The server builds no request body for these events. A remote message
/// asked about afterwards confirms the receiver is reachable.
#[tokio::test]
async fn only_remote_events_outside_the_exclusions_are_asked() -> Result {
	let Some((listener, fixture)) = serving(checking).await? else {
		return Ok(());
	};

	let antispam = &fixture.services.antispam;
	let carol = user_id!("@carol:remote.example");
	let ban = json!({"membership": "ban"});
	let ban = with_state_key(event(bob(), &TimelineEventType::RoomMember, &ban), carol.as_str());
	let check = antispam
		.event_check()
		.expect("the callback is enabled");

	let received = [
		event(bob(), &TimelineEventType::RoomRedaction, &json!({})),
		state(bob(), &TimelineEventType::RoomPowerLevels),
		state(bob(), &TimelineEventType::RoomJoinRules),
		ban,
		event(alice(), &TimelineEventType::RoomMessage, &json!({"body": "ours"})),
	];

	for pdu in received {
		let pdu: PduEvent = from_value(pdu)?;

		antispam
			.check_received_event(&check, &pdu)
			.await
			.expect("never refused");
	}

	let sent = [
		event(alice(), &TimelineEventType::RoomRedaction, &json!({})),
		state(alice(), &TimelineEventType::RoomPowerLevels),
		state(alice(), &TimelineEventType::RoomJoinRules),
	];

	for pdu in sent {
		antispam
			.check_sent_event(&check, &from_value(pdu)?)
			.await?;
	}

	let connected = timeout(QUIET, listener.accept()).await;
	let bodies = antispam.event_bodies.load(Ordering::Relaxed);

	assert!(connected.is_err(), "no excluded or local event is asked about");
	assert_eq!(bodies, 0, "nor has a body built");

	let message = event(bob(), &TimelineEventType::RoomMessage, &json!({}));
	let message: PduEvent = from_value(message)?;
	let checked = antispam.check_received_event(&check, &message);
	let (asked, recorded) = join(checked, answered(&listener, OK, "{}")).await;

	assert!(asked.is_ok(), "a remote message is allowed");
	assert_eq!(recorded.line, "POST /a/check_event_for_spam HTTP/1.1");

	Ok(())
}

/// A backfilled event is asked about once its policy check passes.
///
/// A deny skips it marked soft-failed, an allow prepends it, and a receiver
/// failing closed defers it unmarked, to be asked again when offered again.
#[tokio::test]
async fn a_backfilled_event_is_asked() -> Result {
	let Some((listener, fixture)) = serving(closed).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!backfilled:remote.example");
	let (key, auth) = joined_room(services, &listener, room).await?;
	let cases = [
		("denied", DENY, SPAM, true),
		("prepended", OK, "{}", false),
		// Last, since a fault backs the receiver off.
		("deferred", FAILED, "{}", false),
	];

	for (expected, status, body, marked) in cases {
		let event = remote_message(&key, room, &auth, expected)?;
		let event_id = event.0.clone();
		let backfilled = backfill(services, room, event);
		let (outcome, _) = join(backfilled, answered(&listener, status, body)).await;
		let soft_failed = services
			.pdu_metadata
			.is_event_soft_failed(&event_id)
			.await?;

		let actual = match outcome? {
			| Backfilled::Skipped => "denied",
			| Backfilled::Deferred => "deferred",
			| Backfilled::Prepended => "prepended",
		};

		assert_eq!(actual, expected);
		assert_eq!(soft_failed, marked, "{expected}: marked only when denied");
	}

	Ok(())
}

/// A receiver that never answers is asked once, then skipped while it backs
/// off.
///
/// Each event is admitted as the callback fails open, and each skip counts as
/// a fault, so the counters still show every event the receiver missed.
#[tokio::test]
async fn a_hung_receiver_costs_one_timeout() -> Result {
	let config =
		|base: &str| only(with(receiver(base, "a", &[EVENT_CHECK]), "timeout", json!(1)));

	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!hung:remote.example");
	let RemoteRoom { key, auth, join: creator } = remote_room(services, room).await?;
	let first = remote_message(&key, room, &auth, "first")?;
	let second = remote_message(&key, room, &auth, "second")?;

	// The listener never accepts, so the ask about the join waits out its
	// timeout; the messages follow at once, inside the window it opens.
	let joined = receive(services, remote(), room, creator).await?;
	let first = receive(services, remote(), room, first).await?;
	let second = receive(services, remote(), room, second).await?;
	let hung = timeout(QUIET, listener.accept()).await;
	let more = timeout(QUIET, listener.accept()).await;
	let faults = services.antispam.metrics()[Callback::CheckEventForSpam].fault_open;

	assert!(joined.is_some() && first.is_some() && second.is_some(), "each is admitted");
	assert!(hung.is_ok(), "the first ask connected");
	assert!(more.is_err(), "and no other did");
	assert_eq!(faults, 3, "the skipped asks count as faults");

	Ok(())
}

fn event(sender: &UserId, kind: &TimelineEventType, content: &JsonValue) -> JsonValue {
	let room = room_id!("!direct:remote.example");

	pdu_json(event_id!("$event"), room, sender, kind, content)
}

fn state(sender: &UserId, kind: &TimelineEventType) -> JsonValue {
	with_state_key(event(sender, kind, &json!({})), "")
}
