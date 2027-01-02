//! A crash on either side of a local state event's write leaves its state,
//! fresh delta included, wholly committed or wholly absent.
//!
//! Each test builds the same invite-only room as a twin, which is sent a topic
//! uninterrupted, and as a crashed room, whose process ends at the topic's
//! first write before or after the WAL holds it, or right after its send
//! returns. A crash before the write also builds a room the topic never
//! reaches. The event's ID and delta are known only once the send builds them,
//! so the exit watches their maps by the narrowest key known before. There is
//! no redelivery: a client's retry is a new event.

use ruma::{
	RoomId, UserId,
	events::{
		StateEventType,
		room::{name::RoomNameEventContent, topic::RoomTopicEventContent},
	},
	room_id, user_id,
};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{SEP, keyval::KeyBuf};
use tuwunel_matrix::pdu::PduBuilder;

use crate::{
	Services,
	test_utils::{Crash, WatchedRow, crash_at_write, invite_only, phased_fixture, view},
};

#[tokio::test]
async fn before_the_write_the_room_is_unchanged() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => crash_sending(services, Crash::Before).await,
		| _ => matched(services, unreached()).await,
	}
}

/// A crash after a local state event's write keeps its state whole, and a
/// later state event builds on it.
///
/// The later event cites the topic and keeps it in the room's state.
#[tokio::test]
async fn after_the_write_its_state_holds_for_the_next_event() -> Result {
	let Some((phase, fixture)) = phased_fixture(3, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => crash_sending(services, Crash::After).await,
		| 1 => recovered(services).await,
		| _ => built_on(services).await,
	}
}

/// A local state event is durable once its send returns.
///
/// The process ends right after the call with no flush of its own, as a crash
/// would, and the restart finds the event whole.
#[tokio::test]
async fn a_send_is_durable_when_it_returns() -> Result {
	let Some((phase, fixture)) = phased_fixture(2, |_| Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => ended_after_sending(services).await,
		| _ => matched(services, twin()).await,
	}
}

/// With `rocksdb.fsync_local_events`, a local state event is out of the
/// process before anything hears of it.
///
/// The same crash leaves the room unchanged by default.
#[tokio::test]
async fn a_synced_event_outlives_a_crash_at_its_write() -> Result {
	let synced = |_| Figment::new().merge(("rocksdb.fsync_local_events", true));
	let Some((phase, fixture)) = phased_fixture(2, synced).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	match phase {
		| 0 => crash_sending(services, Crash::Before).await,
		| _ => matched(services, twin()).await,
	}
}

/// Builds the rooms, sends the twin its topic, then ends the process at the
/// crashed room's topic's write.
///
/// The room the topic never reaches is built only for a crash before the write,
/// the one compared with it.
async fn crash_sending(services: &Services, crash: Crash) -> Result {
	if matches!(crash, Crash::Before) {
		built(services, unreached()).await?;
	}

	built(services, twin()).await?;
	set_topic(services, twin()).await?;
	built(services, crashed()).await?;

	let rows = core_rows(crashed());

	crash_at_write(services, &rows, crash, set_topic(services, crashed())).await
}

/// Reads the topic's timeline row and association back from the crashed room,
/// reopened before anything runs, then compares the room with the twin.
///
/// The view reads neither row, so a mapping or association committed apart
/// from the topic's write fails here.
async fn recovered(services: &Services) -> Result {
	let topic = services
		.state_accessor
		.room_state_get_id(crashed(), &StateEventType::RoomTopic, "")
		.await?;

	let placed = services.timeline.get_pdu_id(&topic).await;
	let association = services.state.pdu_shortstatehash(&topic).await;

	assert!(placed.is_ok() && association.is_ok(), "the topic has its row and association");

	matched(services, twin()).await
}

/// Compares the crashed room, reopened before anything runs, with `room`.
///
/// A phase starts no worker, so the comparison reads the rows the restart
/// recovered before anything acts on them.
async fn matched(services: &Services, room: &RoomId) -> Result {
	let expected = view(services, room).await?;

	assert_eq!(view(services, crashed()).await?, expected, "the crashed room matches {room}");

	Ok(())
}

/// A later state event in the crashed room and the twin cites the topic and
/// keeps it in the room's state, and the two rooms still match.
///
/// The topic's ID is read before the later event is sent, so the event's
/// predecessor and the room's state after it are both checked against it.
async fn built_on(services: &Services) -> Result {
	let room = crashed();
	let topic = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomTopic, "")
		.await?;

	for room in [twin(), crashed()] {
		let state_lock = services.state.mutex.lock(room).await;
		let name = PduBuilder::state("", &RoomNameEventContent::new("built on".into()));

		services
			.timeline
			.build_and_append_pdu(name, creator(), room, &state_lock)
			.await?;
	}

	let latest = services.timeline.latest_pdu_in_room(room).await?;
	let kept = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::RoomTopic, "")
		.await?;

	assert!(latest.prev_events.iter().eq([&topic]), "the later event cites the topic");
	assert_eq!(kept, topic, "and keeps it in the room's state");
	assert_eq!(view(services, room).await?, view(services, twin()).await?, "as the twin's");

	Ok(())
}

/// Sends the twin and the crashed room their topics, then ends the process
/// with no flush.
///
/// Building the crashed room flushes the twin's write, so only the crashed
/// room's rests on the send's own flush.
async fn ended_after_sending(services: &Services) -> Result {
	built(services, twin()).await?;
	set_topic(services, twin()).await?;
	built(services, crashed()).await?;
	set_topic(services, crashed()).await?;

	Crash::Before.kill(&services.db.engine)
}

/// Returns the rows of `room` a state event's write commits, each by the
/// narrowest key known before the event is built.
///
/// Its timeline row, association and fresh delta are keyed by its ID, short
/// ID and new snapshot, so their whole maps are watched; nothing else writes
/// to them meanwhile. Its leaf and references are watched by the room's ID and
/// a separator, and the room's pointer by the room's ID alone.
fn core_rows(room: &RoomId) -> [WatchedRow; 6] {
	let in_room = KeyBuf::from_slice(&[room.as_bytes(), &[SEP]].concat());

	[
		("eventid_pduid", KeyBuf::new()),
		("roomid_pduleaves", in_room.clone()),
		("referencedevents", in_room),
		("shorteventid_shortstatehash", KeyBuf::new()),
		("roomid_shortstatehash", KeyBuf::from_slice(room.as_bytes())),
		("shortstatehash_statediff", KeyBuf::new()),
	]
}

async fn built(services: &Services, room: &RoomId) -> Result {
	let state_lock = services.state.mutex.lock(room).await;

	invite_only(services, room, creator(), &state_lock).await
}

async fn set_topic(services: &Services, room: &RoomId) -> Result {
	let state_lock = services.state.mutex.lock(room).await;
	let topic = PduBuilder::state("", &RoomTopicEventContent::new("crashed".into()));

	services
		.timeline
		.build_and_append_pdu(topic, creator(), room, &state_lock)
		.await
		.map(drop)
}

fn creator() -> &'static UserId { user_id!("@creator:localhost") }

fn unreached() -> &'static RoomId { room_id!("!unreached:localhost") }

fn twin() -> &'static RoomId { room_id!("!twin:localhost") }

fn crashed() -> &'static RoomId { room_id!("!crashed:localhost") }
