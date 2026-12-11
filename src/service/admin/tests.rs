use std::{iter::once, sync::Arc, time::Duration};

use futures::TryStreamExt;
use ruma::{EventId, OwnedEventId, RoomId, events::room::message::MessageType, room_id};
use serde_json::{from_value, json};
use tokio::{
	sync::mpsc::{channel, error::TryRecvError},
	time::timeout,
};
use tuwunel_core::{Result, config::Figment, err, utils::IterStream};
use tuwunel_matrix::{PduEvent, RawPduId};

use super::{
	COMMAND_QUEUE_LIMIT, Queue,
	notices::{notice_markdown, text_markdown},
};
use crate::{
	Service as _, Services,
	test_utils::{Warnings, fixture, pdu_json},
};

const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

const APPEND_TIMEOUT: Duration = Duration::from_secs(10);

const MARKDOWN: &str = "## Heading\n\n**bold** and `code`";

const REFUSED: &str = "Admin command queue full; command refused.";

#[tokio::test]
async fn interrupt_before_first_poll_stops_the_worker() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let admin = &fixture.services.admin;

	admin.interrupt().await;

	timeout(EXIT_TIMEOUT, Arc::clone(admin).worker())
		.await
		.map_err(|_| err!("admin worker kept running after an earlier interrupt"))??;

	let closed = matches!(*admin.queue.read().expect("locked for reading"), Queue::Closed);

	assert!(closed, "the worker reopened an interrupted queue");

	Ok(())
}

#[test]
fn only_an_interrupt_keeps_a_worker_from_opening() {
	let open = |mut queue: Queue| (queue.open(), queue);
	let live = |queue: &Queue| {
		queue
			.sender()
			.is_some_and(|sender| !sender.is_closed())
	};

	let (receiver, first) = open(Queue::Pending);

	assert!(receiver.is_some() && live(&first), "a first worker must open the queue");

	let (receiver, restarted) = open(Queue::Open(channel(1).0));

	assert!(
		receiver.is_some() && live(&restarted),
		"a restarted worker must replace the dead queue"
	);

	let (receiver, interrupted) = open(Queue::Closed);

	assert!(
		receiver.is_none() && matches!(interrupted, Queue::Closed),
		"a worker must not reopen an interrupted queue"
	);
}

#[test]
fn markdown_content_keeps_msgtype_and_body() {
	let formatted = cfg!(feature = "markdown");

	let MessageType::Notice(notice) = notice_markdown(MARKDOWN).msgtype else {
		panic!("a notice must stay an m.notice");
	};

	assert_eq!(notice.body, MARKDOWN, "a notice must keep its source as the body");
	assert_eq!(
		notice.formatted.is_some(),
		formatted,
		"a notice must carry HTML exactly when the build renders Markdown"
	);

	let MessageType::Text(text) = text_markdown(MARKDOWN).msgtype else {
		panic!("a message must stay an m.text");
	};

	assert_eq!(text.body, MARKDOWN, "a message must keep its source as the body");
	assert_eq!(
		text.formatted.is_some(),
		formatted,
		"a message must carry HTML exactly when the build renders Markdown"
	);
}

/// A full command queue refuses an admin command without holding up the
/// append of the event carrying it.
///
/// The test holds the queue's receiving half, so nothing consumes it. The
/// refused command never arrives while the commands around it keep their order
/// and reply ids, and an unopened or closed queue still fails the append after
/// storing the event.
#[tokio::test]
async fn a_full_queue_refuses_a_command_without_waiting() -> Result {
	let config = Figment::new().merge(("admin.escape_commands", true));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room_id = room_id!("!commands:localhost");
	let server_user = &services.globals.server_user;

	services
		.short
		.get_or_create_shortroomid(room_id)
		.await?;

	let unopened = append_command(services, room_id, 0).await;

	assert!(
		unopened.is_err_and(|e| e.to_string().contains("unavailable")),
		"an unopened queue must fail the append as unavailable"
	);

	assert!(stored(services, 0).await, "the unopened queue's event must be stored");

	let mut receiver = services
		.admin
		.queue
		.write()
		.expect("locked for writing")
		.open()
		.expect("a pending queue opens"); // try_recv takes &mut self

	let queued = 1..=COMMAND_QUEUE_LIMIT;
	let refused = COMMAND_QUEUE_LIMIT.saturating_add(1);
	let later = refused.saturating_add(1);
	let closing = later.saturating_add(1);

	queued
		.clone()
		.try_stream()
		.try_for_each(async |n| {
			append_command(services, room_id, n)
				.await
				.map(|_| ())
		})
		.await?;

	let warnings = Warnings::capture();
	let full = timeout(APPEND_TIMEOUT, append_command(services, room_id, refused))
		.await
		.map_err(|_| err!("the append waited for a slot in the full queue"))?;

	let refused_id = services
		.timeline
		.get_pdu_id(&command_id(refused))
		.await?;

	assert_eq!(full?, refused_id, "a full queue must return the stored event's id");
	assert!(warnings.warned("message", REFUSED), "the refusal must be logged");

	let arrived: Vec<_> = queued
		.clone()
		.map(|_| {
			receiver
				.try_recv()
				.map(|input| (input.reply_id, input.sender))
		})
		.collect::<Result<_, _>>()
		.map_err(|e| err!("a queued command did not arrive: {e:?}"))?;

	let expected: Vec<_> = queued
		.map(|n| (Some(command_id(n)), Some(server_user.clone())))
		.collect();

	assert_eq!(arrived, expected, "queued commands must arrive in order, as sent");
	assert!(
		matches!(receiver.try_recv(), Err(TryRecvError::Empty)),
		"the refused command must never arrive"
	);

	append_command(services, room_id, later).await?;

	let next = receiver
		.try_recv()
		.ok()
		.and_then(|input| input.reply_id);

	assert_eq!(next, Some(command_id(later)), "a command after the drain must arrive next");

	drop(receiver);

	let closed = append_command(services, room_id, closing).await;

	assert!(
		closed.is_err_and(|e| e.to_string().contains("Failed to enqueue")),
		"a closed queue must fail the append"
	);

	assert!(stored(services, closing).await, "the closed queue's event must be stored");

	Ok(())
}

/// Appends the `n`th escaped admin command from the server user to a room's
/// timeline.
///
/// The server user is an admin by identity, so the command qualifies outside
/// an admin room; the event carries a placeholder hash and no state.
async fn append_command(services: &Services, room_id: &RoomId, n: usize) -> Result<RawPduId> {
	let event_id = command_id(n);
	let content = json!({ "msgtype": "m.text", "body": format!("\\!admin server uptime {n}") });
	let event =
		pdu_json(&event_id, room_id, &services.globals.server_user, "m.room.message", &content);

	let pdu: PduEvent = from_value(event.clone())?;
	let state_lock = services.state.mutex.lock(room_id).await;

	services
		.timeline
		.append_pdu(&pdu, from_value(event)?, once(&*pdu.event_id), None, &state_lock)
		.await
}

async fn stored(services: &Services, n: usize) -> bool {
	services
		.timeline
		.get_pdu_id(&command_id(n))
		.await
		.is_ok()
}

fn command_id(n: usize) -> OwnedEventId {
	EventId::parse(format!("$command{n}:localhost")).expect("a valid event id")
}
