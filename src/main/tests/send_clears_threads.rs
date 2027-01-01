#![cfg(test)]

use std::time::Duration;

use serde_json::json;
use tuwunel_core::{
	Err, Result, err, implement,
	ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId},
	utils::BoolExt,
};
use tuwunel_service::Services;

use self::{
	client::{Client, poll_until, register},
	fixture::boot,
};

mod client;
mod fixture;

#[path = "client/event.rs"]
mod event;

#[expect(dead_code)] // Only `get_url` is used, by the thread add-on.
#[path = "client/get.rs"]
mod get;

#[expect(dead_code)] // Only the self-membership action is used from the add-on.
#[path = "client/membership.rs"]
mod membership;

#[path = "client/profile.rs"]
mod profile;

#[path = "client/put.rs"]
mod put;

#[path = "client/react.rs"]
mod react;

#[expect(dead_code)] // Only the reply is used from the thread add-on.
#[path = "client/thread.rs"]
mod thread;

const COUNT_DEADLINE: Duration = Duration::from_secs(5);
const READER_TOKEN: &str = "send-clears-threads-reader-token";
const SENDER_TOKEN: &str = "send-clears-threads-sender-token";

/// A room holding one unread message and one unread reply in each of two threads.
///
/// The reader has read both thread roots and nothing sent after them.
struct Unread<'a> {
	reader: Client<'a>,
	sender: Client<'a>,
	reader_id: OwnedUserId,
	room: OwnedRoomId,
	root_a: OwnedEventId,
	root_b: OwnedEventId,
	reply_b: OwnedEventId,
}

#[test]
fn sending_clears_every_thread_by_default() -> Result {
	let options = ["logging.global_default=false"];

	boot("send-clears-threads", options, async |services, base| {
		let unread = prepare(services, base).await?;

		unread
			.reader
			.send_text(&unread.room, "main", "to the room")
			.await?;

		expect_counts(&unread, [0, 0, 0]).await
	})
}

#[test]
fn sending_clears_only_its_own_timeline_when_off() -> Result {
	let options = ["logging.global_default=false", "push.send_clears_threads=false"];

	boot("send-keeps-threads", options, async |services, base| {
		let unread = prepare(services, base).await?;
		let Unread {
			reader, sender, room, root_a, reply_b, ..
		} = &unread;

		reader.reply(room, "reply", root_a).await?;
		expect_counts(&unread, [1, 0, 1]).await?;

		reader
			.send_text(room, "main", "to the room")
			.await?;

		expect_counts(&unread, [0, 0, 1]).await?;

		sender
			.reply(room, "reply-a-again", root_a)
			.await?;

		settle(&unread, [0, 1, 1]).await?;

		// A reaction names no thread itself; it belongs to the one it reacts in.
		let sent = reader
			.react(room, "reaction", reply_b, "+1")
			.await?;

		expect_counts(&unread, [0, 1, 0]).await?;

		// An unthreaded receipt still covers what sending left unread.
		reader.receipt(room, &sent).await?;
		expect_counts(&unread, [0, 0, 0]).await
	})
}

#[test]
fn reactions_and_renames_keep_the_counts_when_off() -> Result {
	let options = [
		"logging.global_default=false",
		"push.send_clears_on_every_event=false",
		"push.send_clears_threads=false",
	];

	boot("send-keeps-counts", options, async |services, base| {
		let unread = prepare(services, base).await?;
		let Unread {
			reader, reader_id, room, root_a, reply_b, ..
		} = &unread;

		reader
			.react(room, "reaction", reply_b, "+1")
			.await?;

		expect_counts(&unread, [1, 1, 1]).await?;

		reader.rename(reader_id, "Renamed").await?;
		expect_counts(&unread, [1, 1, 1]).await?;

		reader
			.send_text(room, "main", "to the room")
			.await?;

		expect_counts(&unread, [0, 1, 1]).await?;

		reader.reply(room, "reply", root_a).await?;
		expect_counts(&unread, [0, 0, 1]).await
	})
}

async fn prepare<'a>(services: &'a Services, base: &'a str) -> Result<Unread<'a>> {
	let reader_id = register(services, "sendclearsreader", READER_TOKEN).await?;

	register(services, "sendclearssender", SENDER_TOKEN).await?;

	let reader = Client { services, base, token: READER_TOKEN };
	let sender = Client { services, base, token: SENDER_TOKEN };
	let room = sender
		.create_room(&json!({ "preset": "public_chat" }))
		.await?;

	reader.act(&room, "join").await?;

	let root_a = sender
		.send_text(&room, "root-a", "root a")
		.await?;

	let root_b = sender
		.send_text(&room, "root-b", "root b")
		.await?;

	reader.receipt(&room, &root_b).await?;
	sender.reply(&room, "reply-a", &root_a).await?;

	let reply_b = sender.reply(&room, "reply-b", &root_b).await?;

	sender
		.send_text(&room, "unread", "main unread")
		.await?;

	let unread = Unread {
		reader,
		sender,
		reader_id,
		room,
		root_a,
		root_b,
		reply_b,
	};

	settle(&unread, [1, 1, 1]).await?;

	Ok(unread)
}

/// Sends an unthreaded read receipt for `event_id`.
///
/// It covers the main timeline and every thread up to the event.
#[implement(Client, params = "<'_>")]
#[tracing::instrument(level = "debug", skip_all)]
async fn receipt(&self, room_id: &RoomId, event_id: &EventId) -> Result {
	let path = format!("rooms/{room_id}/receipt/m.read/{event_id}");

	self.post(&path, &json!({})).await.map(drop)
}

// The sender's own read commits with the event, so no wait is needed.
async fn expect_counts(unread: &Unread<'_>, want: [u64; 3]) -> Result {
	let got = counts(unread).await;

	if got != want {
		return Err!("unread counts [main, thread A, thread B] are {got:?}, not {want:?}");
	}

	Ok(())
}

// Another user's events are counted after their request returns.
async fn settle(unread: &Unread<'_>, want: [u64; 3]) -> Result {
	poll_until(COUNT_DEADLINE, async || counts(unread).await == want)
		.await
		.into_option()
		.ok_or_else(|| err!("the unread counts did not settle at {want:?}"))
}

#[tracing::instrument(level = "debug", skip_all)]
async fn counts(
	Unread {
		reader, reader_id, room, root_a, root_b, ..
	}: &Unread<'_>,
) -> [u64; 3] {
	let pusher = &reader.services.pusher;
	let main = pusher.notification_count(reader_id, room).await;
	let threads = pusher
		.thread_notification_counts(reader_id, room)
		.await;

	let thread = |root: &OwnedEventId| threads.get(root).map_or(0, |(count, _)| *count);

	[main, thread(root_a), thread(root_b)]
}
