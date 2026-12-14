//! A remote user's own join is asked `accept_make_join` when a receiver sets
//! `check_all_joins`, whether the joining server sends it or a peer pushes it.
//!
//! A joining server's join is soft-failed on any refusal, a pushed one only on
//! a deny. A backfilled join, a local user's join and any other member event
//! are never asked about.

use std::time::Duration;

use futures::future::join;
use ruma::{
	RoomId, RoomVersionId, UserId, api::error::ErrorKind, event_id, events::TimelineEventType,
	room_id, user_id,
};
use serde_json::{Value as JsonValue, from_slice, from_value, json};
use tuwunel_core::{Result, config::Figment, utils::future::within};
use tuwunel_matrix::PduEvent;

use super::{
	EVENT_CHECK, FAILED, OK, Recorded, RemoteRoom, SPAM, SignedEvent, answered, backfill, bob,
	connects, local_room, only, receiver, remote, remote_message, remote_room, serving, with,
};
use crate::{
	Services,
	antispam::Vetted,
	rooms::timeline::Backfilled,
	test_utils::{alice, creator_join, pdu_json, receive, remote_signed, with_state_key},
};

const VETO: &str = "POST /a/accept_make_join HTTP/1.1";

const DENY: &str = "HTTP/1.1 403 Forbidden";

/// A pushed join is asked about by its sender and room, and a deny soft-fails
/// it.
///
/// Offered again, it is admitted when the receiver cannot answer, though the
/// veto fails closed, since nothing would offer it a third time.
#[tokio::test]
async fn a_pushed_join_is_vetoed_only_on_a_deny() -> Result {
	let Some((listener, fixture)) = serving(veto).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!pushed:remote.example");
	let RemoteRoom { join: creator, .. } = remote_join(services, room).await?;
	let join_id = creator.0.clone();
	let pushed = receive(services, remote(), room, creator.clone());
	let (handled, recorded) = join(pushed, answered(&listener, DENY, SPAM)).await;
	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&join_id)
		.await?;

	assert_eq!(recorded.line, VETO);
	assert_eq!(body(&recorded), json!({"user": bob(), "room": room}));
	assert!(handled?.is_none(), "a denied join is not placed");
	assert!(soft_failed, "it is soft-failed");

	// Clearing the backoff stands in for its retry window passing.
	services
		.event_handler
		.clear_delivery_backoff(&join_id)
		.await;

	let pushed = receive(services, remote(), room, creator);
	let (handled, recorded) = join(pushed, answered(&listener, FAILED, "{}")).await;

	assert_eq!(recorded.line, VETO);
	assert!(handled?.is_some(), "a fault admits it");

	Ok(())
}

fn veto(base: &str) -> Figment { vetoing(base, &[]) }

fn vetoing(base: &str, callbacks: &[&str]) -> Figment { only(vetoer(base, "a", callbacks)) }

fn vetoer(base: &str, id: &str, callbacks: &[&str]) -> JsonValue {
	with(receiver(base, id, callbacks), "check_all_joins", json!(true))
}

/// A remote room Bob created, which this server follows, with Bob's own join.
///
/// The shared fixture's join of Bob is sent by another user, so it is no
/// one's own join; this one replaces it, and Bob's later events cite it.
async fn remote_join(services: &Services, room: &RoomId) -> Result<RemoteRoom> {
	let RemoteRoom { key, auth: [create_id, _], .. } = remote_room(services, room).await?;
	let user = bob();
	let join = with(creator_join(room, user.as_str(), &create_id), "sender", json!(user));
	let join = remote_signed(remote(), &key, &RoomVersionId::V11, join)?;
	let auth = [create_id, join.0.clone()];

	Ok(RemoteRoom { key, auth, join })
}

fn body(recorded: &Recorded) -> JsonValue { from_slice(&recorded.body).expect("JSON body") }

/// A joining server's own join is soft-failed on a deny and on a fault, and
/// placed once allowed.
///
/// The joining server awaits the answer and may try again or join elsewhere,
/// so a receiver failing closed refuses the join as a deny does.
#[tokio::test]
async fn a_joining_servers_join_is_vetoed_on_any_refusal() -> Result {
	let Some((listener, fixture)) = serving(veto).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!joining:remote.example");
	let RemoteRoom { join: creator, .. } = remote_join(services, room).await?;
	let join_id = creator.0.clone();
	let cases = [(DENY, SPAM, false), (FAILED, "{}", false), (OK, "{}", true)];

	for (status, answer, placed) in cases {
		services
			.event_handler
			.clear_delivery_backoff(&join_id)
			.await;

		let sent = joining(services, room, creator.clone());
		let (handled, recorded) = join(sent, answered(&listener, status, answer)).await;

		assert_eq!(recorded.line, VETO, "{status}");
		assert_eq!(handled?, placed, "{status}");
	}

	Ok(())
}

/// A denied join stays soft-failed when a later event brings it back.
///
/// Bob's next message cites the join, so the join is weighed again as a
/// previous event; the veto is asked again rather than skipping it as a gap
/// fill.
#[tokio::test]
async fn a_denied_join_brought_back_is_vetoed_again() -> Result {
	let Some((listener, fixture)) = serving(veto).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!brought:remote.example");
	let RemoteRoom { key, auth, join: own } = remote_join(services, room).await?;
	let join_id = own.0.clone();
	let pushed = receive(services, remote(), room, own);
	let (handled, _) = join(pushed, answered(&listener, DENY, SPAM)).await;

	assert!(handled?.is_none(), "a denied join is not placed");

	services
		.event_handler
		.clear_delivery_backoff(&join_id)
		.await;

	let message = remote_message(&key, room, &auth, "after")?;
	let pushed = receive(services, remote(), room, message);
	let (handled, recorded) = join(pushed, answered(&listener, DENY, SPAM)).await;
	let soft_failed = services
		.pdu_metadata
		.is_event_soft_failed(&join_id)
		.await?;

	assert_eq!(recorded.line, VETO, "the join is asked again");
	assert_eq!(body(&recorded), json!({"user": bob(), "room": room}));
	assert!(soft_failed, "and stays soft-failed");
	assert!(handled?.is_none(), "so the message citing it is not placed");

	Ok(())
}

/// A fault never ends the walk for a pushed join, so a later receiver's deny
/// still soft-fails it; a joining server's join stops at the first closed
/// fault.
///
/// Both receivers set `check_all_joins`, and `a` is asked first.
#[tokio::test]
async fn a_pushed_join_walks_past_a_fault() -> Result {
	let config = |base: &str| veto(base).merge(("antispam.b", vetoer(base, "b", &[])));

	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!walked:remote.example");
	let RemoteRoom { join: own, .. } = remote_join(services, room).await?;
	let join_id = own.0.clone();
	let answers = async {
		let faulted = answered(&listener, FAILED, "{}").await;
		let denied = answered(&listener, DENY, SPAM).await;

		(faulted, denied)
	};

	let pushed = receive(services, remote(), room, own.clone());
	let (handled, (faulted, denied)) = join(pushed, answers).await;

	assert_eq!(faulted.line, VETO);
	assert_eq!(denied.line, "POST /b/accept_make_join HTTP/1.1");
	assert!(handled?.is_none(), "b's deny soft-fails the join");

	services
		.event_handler
		.clear_delivery_backoff(&join_id)
		.await;

	let sent = joining(services, room, own);
	let (placed, faulted) = join(sent, answered(&listener, FAILED, "{}")).await;
	let b_asked = connects(&listener).await;

	assert_eq!(faulted.line, VETO);
	assert!(!placed?, "a's closed fault refuses the joining server's join");
	assert!(!b_asked, "and b is not asked");

	Ok(())
}

/// Hands a join to the receive path as the joining server's `send_join`.
///
/// Returns whether the join was placed.
#[tracing::instrument(level = "debug", skip_all)]
async fn joining(
	services: &Services,
	room: &RoomId,
	(event_id, event): SignedEvent,
) -> Result<bool> {
	let handled =
		services
			.event_handler
			.handle_join_pdu(remote(), room, &event_id, from_value(event)?);

	within(Duration::from_secs(10), handled, "the receive path did not stop at the checks")
		.await?
		.map(|handled| handled.is_some())
}

/// The event check precedes the join veto on a pushed join.
///
/// A deny at the event check soft-fails the join and skips the veto.
#[tokio::test]
async fn the_veto_asks_after_the_event_check() -> Result {
	let config = |base: &str| vetoing(base, &[EVENT_CHECK]);
	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!ordered:remote.example");
	let RemoteRoom { join: creator, .. } = remote_join(services, room).await?;
	let join_id = creator.0.clone();
	let answers = async {
		let event = answered(&listener, OK, "{}").await;
		let veto = answered(&listener, DENY, SPAM).await;

		(event, veto)
	};

	let pushed = receive(services, remote(), room, creator.clone());
	let (handled, (event, veto)) = join(pushed, answers).await;

	assert_eq!(event.line, "POST /a/check_event_for_spam HTTP/1.1");
	assert_eq!(veto.line, VETO);
	assert!(handled?.is_none(), "the veto's deny soft-fails the join");

	services
		.event_handler
		.clear_delivery_backoff(&join_id)
		.await;

	let pushed = receive(services, remote(), room, creator);
	let (handled, event) = join(pushed, answered(&listener, DENY, SPAM)).await;
	let vetoed = connects(&listener).await;

	assert_eq!(event.line, "POST /a/check_event_for_spam HTTP/1.1");
	assert!(handled?.is_none(), "the event check's deny soft-fails the join");
	assert!(!vetoed, "and the veto is not asked");

	Ok(())
}

/// Only a remote user's own join is asked about, and only by a receiver
/// setting `check_all_joins`.
///
/// A local user's join, a join on another's behalf, a leave, a knock and a
/// message are never asked about, nor is a receiver that lists
/// `accept_make_join` without the key.
#[tokio::test]
async fn only_a_remote_users_own_join_is_vetoed() -> Result {
	let config =
		|base: &str| veto(base).merge(("antispam.b", receiver(base, "b", &["accept_make_join"])));

	let Some((listener, fixture)) = serving(config).await? else {
		return Ok(());
	};

	let antispam = &fixture.services.antispam;
	let carol = user_id!("@carol:remote.example");
	let message = json!({"msgtype": "m.text", "body": "hello"});
	let message = event(bob(), &TimelineEventType::RoomMessage, &message);
	let unasked = [
		member(alice(), alice(), "join"),
		member(bob(), carol, "join"),
		member(bob(), bob(), "leave"),
		member(bob(), bob(), "knock"),
		message,
	];

	for pdu in unasked {
		let pdu: PduEvent = from_value(pdu)?;

		antispam
			.accept_pushed_join(&pdu)
			.await
			.expect("never refused");
	}

	let connected = connects(&listener).await;

	assert!(!connected, "none is asked about");

	let own: PduEvent = from_value(member(bob(), bob(), "join"))?;
	let vetoed = antispam.accept_pushed_join(&own);
	let (vetoed, recorded) = join(vetoed, answered(&listener, OK, "{}")).await;
	let others = connects(&listener).await;

	assert!(vetoed.is_ok(), "an allowed join stands");
	assert_eq!(recorded.line, VETO);
	assert!(!others, "the receiver without the key is not asked");

	Ok(())
}

fn member(sender: &UserId, target: &UserId, membership: &str) -> JsonValue {
	let content = json!({"membership": membership});
	let member = event(sender, &TimelineEventType::RoomMember, &content);

	with_state_key(member, target.as_str())
}

fn event(sender: &UserId, kind: &TimelineEventType, content: &JsonValue) -> JsonValue {
	let room = room_id!("!veto:remote.example");

	pdu_json(event_id!("$event"), room, sender, kind, content)
}

/// A backfilled join is history, and is never vetoed.
///
/// It is prepended while the receiver setting the key hears nothing.
#[tokio::test]
async fn a_backfilled_join_is_not_vetoed() -> Result {
	let Some((listener, fixture)) = serving(veto).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!backfilled:remote.example");
	let RemoteRoom { join: creator, .. } = remote_join(services, room).await?;
	let backfilled = backfill(services, room, creator).await?;
	let asked = connects(&listener).await;

	assert!(matches!(backfilled, Backfilled::Prepended), "the join is prepended");
	assert!(!asked, "the receiver is not asked");

	Ok(())
}

/// A veto skipped for a joined user holds only while the user stays joined.
///
/// Membership is read again only for a skip: a user still in the room keeps
/// it, and one out of the room has the join refused, so the next attempt is
/// asked the veto.
#[tokio::test]
async fn a_skip_holds_only_while_joined() -> Result {
	let Some((_listener, fixture)) = serving(veto).await? else {
		return Ok(());
	};

	let antispam = &fixture.services.antispam;
	let room = room_id!("!skipped:localhost");
	let carol = user_id!("@carol:localhost");

	local_room(&fixture.services, room).await?;

	let skipped = antispam.may_join(alice(), room).await?;

	assert_eq!(skipped, Vetted::WhileJoined, "a joined user is not asked");

	antispam
		.confirm_join(skipped, alice(), room)
		.await?;

	antispam
		.confirm_join(Vetted::Settled, carol, room)
		.await?;

	let left = antispam
		.confirm_join(Vetted::WhileJoined, carol, room)
		.await
		.expect_err("a skip without the membership is refused");

	assert!(matches!(left.kind(), ErrorKind::Unknown), "{left:?}");

	Ok(())
}
