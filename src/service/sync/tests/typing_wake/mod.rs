use std::{
	iter::once,
	pin::pin,
	sync::Arc,
	task::{Poll, Waker},
};

use ruma::{RoomId, UserId, room_id, user_id};
use tuwunel_core::{
	Result,
	config::Figment,
	utils::{IterStream, time::now_millis},
};
use tuwunel_matrix::pdu::{PduCount, PduId, RawPduId};

use crate::{
	Services,
	sync::RoomWakes,
	test_utils::{Wakes, fixture, poll_once},
};

// In milliseconds; no test waits it out.
const TYPING_FOR: u64 = 60_000;

/// A start, a stop and an expired timeout each wake a watch of their room.
///
/// Each watch is first polled after the change, so a change landing between a
/// sync's registration and its wait is not lost.
#[tokio::test]
async fn each_typing_change_wakes_the_room() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = watched_room(services).await?;
	let watcher = watch_room(services, room).await;

	start_typing(services, room, now_millis().saturating_add(TYPING_FOR)).await?;
	assert!(woken(watcher), "a start");

	let watcher = watch_room(services, room).await;

	services
		.typing
		.typing_remove(typist(), room)
		.await?;

	assert!(woken(watcher), "a stop");

	start_typing(services, room, now_millis().saturating_sub(1)).await?;

	let watcher = watch_room(services, room).await;

	services.typing.last_typing_update(room).await?;
	assert!(woken(watcher), "an expired timeout");

	let watcher = watch_room(services, room).await;

	services.typing.last_typing_update(room).await?;
	assert!(!woken(watcher), "but not a look at a room where nobody types");

	Ok(())
}

/// Typing in a room a sync does not watch never wakes the sync's task.
///
/// Typing in its own room does, which shows the counting waker was registered.
#[tokio::test]
async fn typing_elsewhere_never_wakes_the_sync() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = watched_room(services).await?;
	let elsewhere = room_id!("!watched:localhost.example");
	let deadline = now_millis().saturating_add(TYPING_FOR);
	let wakes = Arc::new(Wakes::default());
	let waker = Waker::from(wakes.clone());
	let mut watcher = pin!(watch_room(services, room).await);

	assert!(poll_once(watcher.as_mut(), &waker).is_pending());

	// Counted after the poll, which may itself have asked for another.
	let armed = wakes.count();

	start_typing(services, elsewhere, deadline).await?;

	assert_eq!(wakes.count(), armed, "typing elsewhere woke the sync");
	assert!(poll_once(watcher.as_mut(), &waker).is_pending());

	let armed = wakes.count();

	start_typing(services, room, deadline).await?;

	assert!(wakes.count() > armed, "typing in the room did not wake the sync");
	assert!(poll_once(watcher, &waker).is_ready());

	Ok(())
}

/// A watch without ephemeral events sleeps through typing and receipts.
///
/// A new event in the room still wakes it.
#[tokio::test]
async fn a_watch_without_ephemeral_events_ignores_them() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = watched_room(services).await?;
	let deadline = now_millis().saturating_add(TYPING_FOR);
	let receipt = services.db.get("readreceiptid_readreceipt")?;
	let pdus = services.db.get("pduid_pdu")?;
	let shortroomid = services.short.get_shortroomid(room).await?;
	let count = PduCount::Normal(1);
	let event: RawPduId = PduId { shortroomid, count }.into();

	for (wakes, woken_by_them) in [(RoomWakes::All, true), (RoomWakes::NoEphemeral, false)] {
		let watcher = watch_with(services, room, wakes).await;

		start_typing(services, room, deadline).await?;
		assert_eq!(woken(watcher), woken_by_them, "typing, {wakes:?}");

		let watcher = watch_with(services, room, wakes).await;

		receipt.put_raw((room, 1_u64, typist()), b"{}");
		assert_eq!(woken(watcher), woken_by_them, "a receipt, {wakes:?}");

		let watcher = watch_with(services, room, wakes).await;

		pdus.insert(&event, b"{}");
		assert!(woken(watcher), "an event, {wakes:?}");
	}

	Ok(())
}

/// Returns a room a watch can register on.
///
/// `watch` skips a room with no short ID.
async fn watched_room(services: &Services) -> Result<&'static RoomId> {
	let room = room_id!("!watched:localhost");

	services
		.short
		.get_or_create_shortroomid(room)
		.await?;

	Ok(room)
}

async fn watch_room<'a>(
	services: &'a Services,
	room: &'a RoomId,
) -> impl Future<Output = ()> + Send + 'a {
	watch_with(services, room, RoomWakes::All).await
}

async fn watch_with<'a>(
	services: &'a Services,
	room: &'a RoomId,
	wakes: RoomWakes,
) -> impl Future<Output = ()> + Send + 'a {
	services
		.sync
		.watch(user_id!("@alice:localhost"), None, once(room).stream(), wakes)
		.await
}

async fn start_typing(services: &Services, room: &RoomId, deadline: u64) -> Result {
	services
		.typing
		.typing_add(typist(), room, deadline)
		.await
}

fn woken(watcher: impl Future<Output = ()>) -> bool {
	matches!(poll_once(pin!(watcher), Waker::noop()), Poll::Ready(()))
}

// Remote, so nothing is sent over federation.
fn typist() -> &'static UserId { user_id!("@typist:remote.example") }
