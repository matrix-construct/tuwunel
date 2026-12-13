//! A local state event or delayed send is asked about under its room's lock,
//! where the policy server signs it, when its caller asks for the check.
//!
//! Membership is never asked about there, nor is an event the server builds
//! for itself.

use futures::future::join;
use ruma::{
	OwnedEventId, RoomId,
	events::room::{
		member::{MembershipState, RoomMemberEventContent},
		topic::RoomTopicEventContent,
	},
	room_id,
};
use tokio::{net::TcpListener, time::timeout};
use tuwunel_core::{Result, utils::result::NotFound};
use tuwunel_matrix::pdu::PduBuilder;

use super::{
	OK, QUIET, Recorded, SPAM, answered, asked, asked_id, checking, local_room, reply, serving,
};
use crate::{
	Services,
	rooms::timeline::Local,
	test_utils::{Fixture, alice, leaves},
};

/// Whether a state event's caller asks the receivers about it.
#[derive(Clone, Copy)]
enum Check {
	Ask,
	Skip,
}

/// A state event is asked about with its room locked, and stored once allowed.
///
/// A member event, and an event whose caller does not ask, are not asked
/// about.
#[tokio::test]
async fn a_state_event_is_asked_under_the_lock() -> Result {
	let room = room_id!("!held:localhost");
	let Some((listener, fixture)) = held(room).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let sent = state(services, room, topic("asked"), Check::Ask);
	let answer = locked_answer(services, &listener, room, OK, "{}");
	let (sent, (recorded, locked)) = join(sent, answer).await;
	let sent = sent?;

	assert!(locked, "the room is locked while the receiver answers");
	assert_eq!(asked_id(&recorded), sent, "the stored event was asked about");

	let member = RoomMemberEventContent::new(MembershipState::Join);
	let member = PduBuilder::state(alice().as_str(), &member);

	state(services, room, member, Check::Ask).await?;
	state(services, room, topic("unasked"), Check::Skip).await?;

	let connected = timeout(QUIET, listener.accept()).await;

	assert!(connected.is_err(), "neither is asked about");

	Ok(())
}

/// A denied state event is refused with the receiver's text and not stored.
///
/// The asked event has no timeline row, and the room's forward extremities
/// are the ones it had before the send.
#[tokio::test]
async fn a_refused_state_event_leaves_the_room_unchanged() -> Result {
	let room = room_id!("!denied:localhost");
	let Some((listener, fixture)) = held(room).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let before = leaves(services, room).await;
	let sent = state(services, room, topic("spam"), Check::Ask);
	let answer = answered(&listener, "HTTP/1.1 403 Forbidden", SPAM);
	let (sent, recorded) = join(sent, answer).await;
	let error = sent.expect_err("the state event is refused");
	let stored = services
		.timeline
		.get_pdu_id(&asked_id(&recorded))
		.await;

	assert_eq!(error.sanitized_message(), "M_FORBIDDEN: Spam.");
	assert!(stored.is_missing(), "the asked event is not stored");
	assert_eq!(leaves(services, room).await, before, "the room's frontier is unchanged");

	Ok(())
}

/// A server with one receiver enabling the event check, and Alice's room.
///
/// `None` in the parent process, whose child ran the test.
async fn held(room: &RoomId) -> Result<Option<(TcpListener, Fixture)>> {
	let Some((listener, fixture)) = serving(checking).await? else {
		return Ok(None);
	};

	local_room(&fixture.services, room).await?;

	Ok(Some((listener, fixture)))
}

/// Sends Alice's state event as a client's request would, under the room's
/// lock for the whole append.
async fn state(
	services: &Services,
	room: &RoomId,
	builder: PduBuilder,
	check: Check,
) -> Result<OwnedEventId> {
	let state_lock = services.state.mutex.lock(room).await;
	let local = Local {
		sender: alice(),
		room_id: room,
		client_txn: None,
		state_lock: &state_lock,
		ask_antispam: matches!(check, Check::Ask),
	};

	services
		.timeline
		.build_and_append_pdu_with(builder, local)
		.await
}

fn topic(text: &str) -> PduBuilder {
	PduBuilder::state("", &RoomTopicEventContent::new(text.to_owned()))
}

/// Answers the receiver's next request, reporting whether the room was locked
/// while it was asked.
///
/// The lock is probed between the request and the answer, while the send
/// waits on the receiver.
async fn locked_answer(
	services: &Services,
	listener: &TcpListener,
	room: &RoomId,
	status: &str,
	body: &str,
) -> (Recorded, bool) {
	let (recorded, stream) = asked(listener).await;
	let locked = services.state.mutex.try_lock(room).is_err();

	reply(stream, status, body).await;

	(recorded, locked)
}
