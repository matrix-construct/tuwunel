#![cfg(test)]

use std::time::Duration;

use serde_json::json;
use tuwunel_core::{
	Err, Result, err,
	ruma::{EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId},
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

#[path = "client/put.rs"]
mod put;

#[expect(dead_code)] // Only the reply is used from the thread add-on.
#[path = "client/thread.rs"]
mod thread;

const COUNT_DEADLINE: Duration = Duration::from_secs(5);
const READER_TOKEN: &str = "send-clears-threads-reader-token";
const SENDER_TOKEN: &str = "send-clears-threads-sender-token";

/// A room with one unread message and one unread reply in each of two threads.
struct Unread {
	reader: OwnedUserId,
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
		let reader = Client { services, base, token: READER_TOKEN };

		reader
			.send_text(&unread.room, "main", "to the room")
			.await?;

		expect_counts(services, &unread, [0, 0, 0]).await
	})
}

#[test]
fn sending_clears_only_its_own_timeline_when_off() -> Result {
	let options = ["logging.global_default=false", "push.send_clears_threads=false"];

	boot("send-keeps-threads", options, async |services, base| {
		let unread = prepare(services, base).await?;
		let reader = Client { services, base, token: READER_TOKEN };

		reader
			.reply(&unread.room, "reply", &unread.root_a)
			.await?;

		expect_counts(services, &unread, [1, 0, 1]).await?;

		reader
			.send_text(&unread.room, "main", "to the room")
			.await?;

		expect_counts(services, &unread, [0, 0, 1]).await?;

		let sender = Client { services, base, token: SENDER_TOKEN };

		sender
			.reply(&unread.room, "reply-a-again", &unread.root_a)
			.await?;

		settle(services, &unread, [0, 1, 1]).await?;

		// A reaction names no thread itself; it belongs to the one it reacts in.
		let reaction = json!({
			"m.relates_to": {
				"rel_type": "m.annotation",
				"event_id": unread.reply_b,
				"key": "+1",
			},
		});

		let path = format!("rooms/{}/send/m.reaction/reaction", unread.room);
		let sent = reader.put_event(&path, &reaction).await?;

		expect_counts(services, &unread, [0, 1, 0]).await?;

		// An unthreaded receipt still covers what sending left unread.
		let path = format!("rooms/{}/receipt/m.read/{sent}", unread.room);

		reader.post(&path, &json!({})).await?;

		expect_counts(services, &unread, [0, 0, 0]).await
	})
}

async fn prepare(services: &Services, base: &str) -> Result<Unread> {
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

	let path = format!("rooms/{room}/receipt/m.read/{root_b}");

	reader.post(&path, &json!({})).await?;
	sender.reply(&room, "reply-a", &root_a).await?;

	let reply_b = sender.reply(&room, "reply-b", &root_b).await?;

	sender
		.send_text(&room, "unread", "main unread")
		.await?;

	let unread = Unread {
		reader: reader_id,
		room,
		root_a,
		root_b,
		reply_b,
	};

	settle(services, &unread, [1, 1, 1]).await?;

	Ok(unread)
}

/// Another user's events are counted after their request returns.
async fn settle(services: &Services, unread: &Unread, want: [u64; 3]) -> Result {
	poll_until(COUNT_DEADLINE, async || counts(services, unread).await == want)
		.await
		.into_option()
		.ok_or_else(|| err!("the unread counts did not settle at {want:?}"))
}

/// The sender's own read commits with the event, so no wait is needed.
async fn expect_counts(services: &Services, unread: &Unread, want: [u64; 3]) -> Result {
	let got = counts(services, unread).await;

	if got != want {
		return Err!("unread counts [main, thread A, thread B] are {got:?}, not {want:?}");
	}

	Ok(())
}

async fn counts(
	services: &Services,
	Unread { reader, room, root_a, root_b, .. }: &Unread,
) -> [u64; 3] {
	[
		services
			.pusher
			.notification_count(reader, room)
			.await,
		thread_count(services, reader, room, root_a).await,
		thread_count(services, reader, room, root_b).await,
	]
}

async fn thread_count(
	services: &Services,
	reader: &UserId,
	room: &RoomId,
	root: &EventId,
) -> u64 {
	services
		.pusher
		.thread_notification_counts(reader, room)
		.await
		.get(root)
		.map_or(0, |(count, _)| *count)
}
