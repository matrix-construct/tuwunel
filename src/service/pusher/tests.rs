mod activated;
mod device;
mod evict;
mod push;

use std::{
	iter::{from_fn, once},
	pin::pin,
	sync::{
		Arc, OnceLock, Weak,
		atomic::{AtomicU64, Ordering},
	},
	task::{Wake, Waker},
	time::Duration,
};

use ruma::{
	CanonicalJsonObject, DeviceId, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId,
	OwnedRoomId, OwnedUserId, RoomId, UserId,
	api::push_gateway::send_event_notification::v1::NotificationPriority,
	device_id, event_id,
	events::{
		GlobalAccountDataEventType,
		push_rules::{PushRulesEvent, PushRulesEventContent},
		receipt::ReceiptThread,
		room::message::RoomMessageEventContent,
	},
	push::{Action, HighlightTweakValue, RuleKind, Ruleset, SoundTweakValue, Tweak},
	room_id, user_id,
};
use serde::Deserialize;
use serde_json::{Value as JsonValue, from_value, json, to_value};
use tokio::{sync::oneshot::channel, time::timeout};
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::{
	Deserialized, Ignore, IgnoreAll, Interfix, Json, SEP, deserialize_from_slice,
	serialize_to_vec,
};
use tuwunel_matrix::pdu::{PduBuilder, PduEvent, PduId, RawPduId};

use super::{Data, ExtractRelatesTo, Notified, notification::UNTHREADED, send::priority};
use crate::{
	Services,
	rooms::read_receipt::PrivateRead,
	test_utils::{
		Redaction, alice, fixture, invite, pdu_json, poll_once, redact, released_after, renamed,
		send, with_state_key,
	},
};

/// The pushkey these tests queue suppressed pushes under.
const PUSHKEY: &str = "pushkey";

/// Long enough for an append, short enough to fail a deadlock quickly.
const APPEND_TIMEOUT: Duration = Duration::from_secs(10);

// Enough commits for some lookup to straddle one.
const READ_ROUNDS: usize = 5_000;

/// What a watcher saw when the write carrying its key first notified it.
#[derive(Debug)]
struct Seen {
	/// Whether the event's id mapping, written with its row, was readable.
	mapped: bool,

	/// The sender's room stamp.
	stamp: Option<u64>,

	/// The sender's room notification count.
	count: Option<u64>,

	/// The position of the sender's unthreaded private marker.
	marker: Option<u64>,

	/// Whether the sender's notification counter was held.
	held: bool,

	/// The sender's suppressed pushes in the room.
	queued: Vec<RawPduId>,
}

/// Records, as its watcher first notifies, what the event's write carried and
/// which counters were held.
///
/// It then queues a suppressed push at the event, as the sender's dispatch
/// could once that write is visible, so the test can tell a push the reset
/// covers from one it does not.
struct AtCommit {
	services: Arc<Services>,
	room: OwnedRoomId,
	sender: OwnedUserId,
	event: OwnedEventId,
	seen: OnceLock<Seen>,
}

const ROOM: &str = "!room:example.com";
const USER: &str = "@user:example.com";
const THREAD_ROOT_A: &str = "$thread_root_a";
const THREAD_ROOT_B: &str = "$thread_root_b";

fn room() -> &'static RoomId { ROOM.try_into().unwrap() }
fn user() -> &'static UserId { USER.try_into().unwrap() }
fn root_a() -> &'static EventId { THREAD_ROOT_A.try_into().unwrap() }
fn root_b() -> &'static EventId { THREAD_ROOT_B.try_into().unwrap() }

fn main_key() -> Vec<u8> { serialize_to_vec((user(), room())).expect("serialize main key") }
fn thread_key(root: &EventId) -> Vec<u8> {
	serialize_to_vec((user(), room(), root)).expect("serialize thread key")
}
fn interfix_prefix() -> Vec<u8> {
	serialize_to_vec((user(), room(), Interfix)).expect("serialize prefix")
}

/// Main `(user, room)` and thread `(user, room, root)` rows share a CF.
/// The `Interfix` prefix appends a trailing separator so a `starts_with`
/// scan matches only the longer 3-tuple shape.
#[test]
fn interfix_prefix_excludes_main_row() {
	let prefix = interfix_prefix();
	let main = main_key();

	assert!(!main.starts_with(&prefix), "Main 2-tuple row must not match thread prefix");
	assert_eq!(prefix.len(), main.len() + 1);
	assert_eq!(&prefix[..main.len()], &*main);
	assert_eq!(*prefix.last().unwrap(), SEP);
}

#[test]
fn interfix_prefix_includes_thread_row() {
	let prefix = interfix_prefix();
	let thread = thread_key(root_a());

	assert!(thread.starts_with(&prefix), "Thread 3-tuple row must match thread prefix");
}

#[test]
fn distinct_threads_have_distinct_keys() {
	assert_ne!(thread_key(root_a()), thread_key(root_b()));
}

/// Sweeping the 3-tuple prefix removes thread rows but not the main row,
/// as an unthreaded `stage_reset` sweeps them.
#[test]
fn thread_prefix_sweep_preserves_main() {
	let prefix = interfix_prefix();
	let main = main_key();
	let a = thread_key(root_a());
	let b = thread_key(root_b());

	assert!(a.starts_with(&prefix));
	assert!(b.starts_with(&prefix));
	assert!(!main.starts_with(&prefix));
}

#[test]
fn notification_key_room_survives_main_and_thread_tail() {
	for key in [main_key(), thread_key(root_a())] {
		let (_, room_id, _): (Ignore, &RoomId, IgnoreAll) =
			deserialize_from_slice(&key).expect("deserialize notification key");

		assert_eq!(room_id, room());
	}
}

/// A reaction relates to the event it annotates, which is the relation
/// MSC3664 follows to notify an author of reactions to their own message.
#[test]
fn reaction_relates_to_the_annotated_event() {
	let content = json!({
		"m.relates_to": {
			"rel_type": "m.annotation",
			"event_id": THREAD_ROOT_A,
			"key": "👍",
		},
	});

	let ExtractRelatesTo { relates_to } =
		from_value(content).expect("deserialize reaction content");

	assert_eq!(relates_to.rel_type.as_deref(), Some("m.annotation"));
	assert_eq!(relates_to.event_id.as_deref(), Some(root_a()));
	assert!(relates_to.in_reply_to.is_none());
}

/// A rich reply carries no `rel_type`, so it is only reachable through the
/// nested `m.in_reply_to`, which MSC3664 matches as its own relation type.
#[test]
fn reply_relates_only_through_in_reply_to() {
	let content = json!({
		"body": "Sounds good",
		"msgtype": "m.text",
		"m.relates_to": {
			"m.in_reply_to": { "event_id": THREAD_ROOT_A },
		},
	});

	let ExtractRelatesTo { relates_to } = from_value(content).expect("deserialize reply content");

	let in_reply_to = relates_to.in_reply_to.map(|reply| reply.event_id);

	assert!(relates_to.rel_type.is_none());
	assert!(relates_to.event_id.is_none());
	assert_eq!(in_reply_to.as_deref(), Some(root_a()));
}

/// A threaded message carries both relations, so both are resolved: the
/// thread root and the reply fallback target.
#[test]
fn threaded_message_relates_to_root_and_reply() {
	let content = json!({
		"body": "Sounds good",
		"msgtype": "m.text",
		"m.relates_to": {
			"rel_type": "m.thread",
			"event_id": THREAD_ROOT_A,
			"is_falling_back": true,
			"m.in_reply_to": { "event_id": THREAD_ROOT_B },
		},
	});

	let ExtractRelatesTo { relates_to } =
		from_value(content).expect("deserialize threaded content");

	let in_reply_to = relates_to.in_reply_to.map(|reply| reply.event_id);

	assert_eq!(relates_to.event_id.as_deref(), Some(root_a()));
	assert_eq!(in_reply_to.as_deref(), Some(root_b()));
}

/// Content without a relation must not resolve one, which is what keeps
/// the lookup off the path of every ordinary message.
#[test]
fn unrelated_message_resolves_no_relation() {
	let content = json!({ "body": "Dinner at 7?", "msgtype": "m.text" });

	assert!(from_value::<ExtractRelatesTo>(content).is_err(), "content carries no relation");
}

/// A notification is high priority for an encrypted event or one whose rules
/// ask for a highlight or a sound, and low otherwise.
///
/// A Web Push notice's `Urgency` follows it in either format.
#[test]
fn priority_follows_encryption_and_tweaks() -> Result {
	let encrypted = pdu("m.room.encrypted")?;
	let message = pdu("m.room.message")?;
	let highlight = [Tweak::Highlight(HighlightTweakValue::Yes)];
	let sound = [Tweak::Sound(SoundTweakValue::Default)];
	let quiet = [Tweak::Highlight(HighlightTweakValue::No)];

	assert_eq!(priority(&encrypted, &[]), NotificationPriority::High);
	assert_eq!(priority(&message, &highlight), NotificationPriority::High);
	assert_eq!(priority(&message, &sound), NotificationPriority::High);
	assert_eq!(priority(&message, &quiet), NotificationPriority::Low);
	assert_eq!(priority(&message, &[]), NotificationPriority::Low);

	Ok(())
}

fn pdu(kind: &str) -> Result<PduEvent> {
	let pdu = from_value(json!({
		"type": kind,
		"content": {},
		"event_id": "$event:example.org",
		"room_id": ROOM,
		"sender": USER,
		"prev_events": [],
		"auth_events": [],
		"origin_server_ts": 1,
		"depth": 1,
		"hashes": { "sha256": "unchecked" },
	}))?;

	Ok(pdu)
}

/// An append stages its sender's marker and reset in the event's own write,
/// under the sender's notification counter lock.
///
/// It clears the suppressed pushes the reset covers only after that write,
/// keeping the one queued at the event itself.
#[tokio::test]
async fn an_append_resets_its_senders_counts_in_the_events_write() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (pusher, receipts) = (&services.pusher, &services.read_receipt);
	let markers = &services.db["roomuserid_privateread"];
	let Data {
		userroomid_notificationcount: notifications,
		userroomid_highlightcount: highlights,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let room = room_id!("!reset:localhost");
	let sender = user_id!("@sender:localhost");
	let root = event_id!("$root:localhost");

	invite(services, room, sender, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let older = json!({ "msgtype": "m.text", "body": "Older" });
	let older = send(services, room, sender, older, &state_lock).await?;
	let older = services.timeline.get_pdu_id(&older).await?;

	seed_counts(&pusher.db, sender, room, root);
	pusher.queue_suppressed_push(sender, PUSHKEY, room, older);

	let read = PrivateRead {
		room_id: room,
		user_id: sender,
		count: 1,
		ts: MilliSecondsSinceUnixEpoch::now(),
		thread: &ReceiptThread::Main,
		announce: false,
	};

	receipts.private_read_set(read).await;

	let gate = receipts
		.last_privateread_update(sender, room)
		.await;

	let builder = PduBuilder::timeline(&RoomMessageEventContent::text_plain("Read"));
	let (pdu, json) = services
		.timeline
		.build_pdu(builder, sender, room, &state_lock)
		.await?;

	let probe = || {
		Arc::new(AtCommit {
			services: services.clone(),
			room: room.to_owned(),
			sender: sender.to_owned(),
			event: pdu.event_id.clone(),
			seen: OnceLock::new(),
		})
	};

	let (counts, marker, row) = (probe(), probe(), probe());
	let counts_watcher =
		pin!(services.db["userroomid_notificationcount"].watch_raw_prefix_once(sender));

	let marker_watcher = pin!(services.db["roomuserid_privateread"].watch_raw_prefix_once(room));
	let row_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	assert!(poll_once(counts_watcher, &Waker::from(counts.clone())).is_pending());
	assert!(poll_once(marker_watcher, &Waker::from(marker.clone())).is_pending());
	assert!(poll_once(row_watcher, &Waker::from(row.clone())).is_pending());

	services
		.timeline
		.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock)
		.await?;

	let event = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	let count = event.pdu_count().into_unsigned();

	for (name, probe) in [("counts", &counts), ("marker", &marker), ("row", &row)] {
		let seen = probe.seen.get().expect("notified");

		assert!(seen.mapped, "{name}: rode the event's write");
		assert_eq!(seen.stamp, Some(count), "{name}: the stamp rode it too");
		assert_eq!(seen.count, Some(0), "{name}: and the cleared count");
		assert_eq!(seen.marker, Some(count), "{name}: and the marker");
		assert!(seen.held, "{name}: the counter held through the commit");
		assert!(seen.queued.contains(&older), "{name}: the covered push cleared after it");
	}

	let ts = u64::from(pdu.origin_server_ts);
	let thread_notifications = notifications.qry(&(sender, room, root)).await;
	let thread_highlights = highlights.qry(&(sender, room, root)).await;
	let thread_stamp = last_reads.qry(&(room, sender, root)).await;
	let kept_stamp = last_reads.qry(&(room, sender, UNTHREADED)).await;
	let thread_marker = markers.qry(&(room, sender, "main")).await;
	let thread_rows =
		[thread_notifications, thread_highlights, thread_stamp, kept_stamp, thread_marker];

	let stamp = pusher
		.last_notification_read(sender, room)
		.await?;

	let marker = receipts
		.private_read_get_count(room, sender)
		.await?;

	let announced = receipts
		.last_privateread_update(sender, room)
		.await;

	assert_eq!(pusher.notification_count(sender, room).await, 0, "the count is cleared");
	assert_eq!(pusher.highlight_count(sender, room).await, 0, "and the highlights");
	assert!(thread_rows.iter().all(Result::is_err), "every thread row is swept");
	assert_eq!(stamp, count, "read through it");
	assert_eq!(marker, (count, Some(ts)), "the marker is at the event");
	assert_eq!(announced, gate, "unannounced");
	assert_eq!(queued(services, sender, room), [event], "the event's own push stays");

	Ok(())
}

/// With `push.send_clears_threads` and `push.send_clears_on_every_event` off, a
/// local user's reply resets its thread alone, while a leave, a knock or
/// anything a remote user sends resets every thread.
///
/// The user's stamp for the thread is what the narrower reset leaves. A remote
/// user's would never be deleted, and one outside the room has no thread to read.
#[tokio::test]
async fn a_remote_or_departing_sender_leaves_no_thread_stamp() -> Result {
	let config = Figment::new()
		.merge(("push.send_clears_threads", false))
		.merge(("push.send_clears_on_every_event", false));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, local) = (room_id!("!reply:localhost"), alice());
	let remote = user_id!("@remote:example.org");

	invite(services, room, local, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = json!({ "msgtype": "m.text", "body": "Root" });
	let root = send(services, room, local, root, &state_lock).await?;

	let reply = |event_id: &EventId, sender: &UserId| thread_reply(event_id, room, sender, &root);
	let reaction = |event_id: &EventId, sender: &UserId| {
		let relation = json!({ "rel_type": "m.annotation", "event_id": root, "key": "+1" });

		pdu_json(event_id, room, sender, "m.reaction", &json!({ "m.relates_to": relation }))
	};

	let member = |event_id: &EventId, membership: &str| {
		let content = json!({ "membership": membership });
		let event = pdu_json(event_id, room, local, "m.room.member", &content);

		with_state_key(event, local.as_str())
	};

	services
		.pusher
		.db
		.roomuserid_lastnotificationread
		.put((room, remote, &root), 1_u64);

	for (sender, event, stamped) in [
		(local, reply(event_id!("$local:localhost"), local), true),
		(remote, reaction(event_id!("$reaction:example.org"), remote), false),
		(remote, reply(event_id!("$remote:example.org"), remote), false),
		(local, member(event_id!("$leave:localhost"), "leave"), false),
		(local, reply(event_id!("$again:localhost"), local), true),
		(local, member(event_id!("$knock:localhost"), "knock"), false),
	] {
		let json = CanonicalJsonObject::deserialize(&event)?;
		let pdu: PduEvent = from_value(event)?;

		services
			.timeline
			.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock)
			.await?;

		let stamps = services
			.pusher
			.thread_last_notification_reads(sender, room)
			.await;

		assert_eq!(stamps.contains_key(&root), stamped, "{sender}'s stamp for the thread");
	}

	Ok(())
}

fn thread_reply(event_id: &EventId, room: &RoomId, sender: &UserId, root: &EventId) -> JsonValue {
	let relation = json!({ "rel_type": "m.thread", "event_id": root });
	let content = json!({ "msgtype": "m.text", "body": "Reply", "m.relates_to": relation });

	pdu_json(event_id, room, sender, "m.room.message", &content)
}

/// A reset waits for the notification counter lock, for the whole room or one
/// thread, and stamps a count taken after it acquired the lock.
///
/// The count taken while the lock is held bounds the stamp from below, so a
/// reset that took its stamp before the lock fails.
#[tokio::test]
async fn a_reset_waits_for_the_notification_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let (user, room, root) = (user(), room(), root_a());
	let counter = (room.to_owned(), user.to_owned());

	for thread in [ReceiptThread::Unthreaded, ReceiptThread::Thread(root.to_owned())] {
		let held = pusher
			.notification_increment_mutex
			.lock(&counter)
			.await;

		let taken = OnceLock::new();
		let meanwhile = async {
			taken.set(*services.globals.next_count()).ok();
		};

		let reset = pusher.reset_notification_counts_for_thread(user, room, None, &thread);

		released_after(held, meanwhile, reset).await;

		let taken = *taken
			.get()
			.expect("taken while the lock was held");

		let stamp = match &thread {
			| ReceiptThread::Thread(root) =>
				pusher
					.last_thread_notification_read(user, room, root)
					.await?,
			| _ => pusher.last_notification_read(user, room).await?,
		};

		assert!(stamp > taken, "{thread:?}: stamped after");
	}

	Ok(())
}

/// A main-timeline read leaves the notifications of the room's threads unread.
///
/// A thread's own read covers them, and so does an unthreaded one, also once a
/// main-timeline read has followed it.
#[tokio::test]
async fn a_main_timeline_read_leaves_thread_notifications_unread() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let (user, room, root) = (user(), room(), root_a());
	let reply = thread_reply(event_id!("$reply:example.org"), room, alice(), root);
	let reply: PduEvent = from_value(reply)?;
	let message = pdu("m.room.message")?;

	let position = || *services.globals.next_count();
	let receipt = async |thread: ReceiptThread| {
		pusher
			.reset_notification_counts_for_thread(user, room, None, &thread)
			.await;
	};

	let read = async |count: u64| {
		let message = pusher
			.notification_read(user, &message, count)
			.await;

		let reply = pusher
			.notification_read(user, &reply, count)
			.await;

		(message, reply)
	};

	let first = position();

	receipt(ReceiptThread::Unthreaded).await;

	let second = position();

	receipt(ReceiptThread::Main).await;

	let third = position();

	assert_eq!(read(first).await, (true, true), "the unthreaded read covers both");
	assert_eq!(read(second).await, (true, false), "the main-timeline read covers no thread");
	assert_eq!(read(third).await, (false, false), "neither is read ahead");

	receipt(ReceiptThread::Thread(root.to_owned())).await;

	assert_eq!(read(third).await, (false, true), "the thread's read covers its reply");

	receipt(ReceiptThread::Unthreaded).await;

	assert_eq!(read(third).await, (true, true), "a later unthreaded read covers both");

	Ok(())
}

/// A reply its thread's read covers stays read while an unthreaded read, which
/// deletes that thread's stamp, commits.
///
/// Another thread asks over and over whether the reply is read, so that some of
/// its lookups straddle such a commit.
#[tokio::test]
async fn a_read_reply_stays_read_through_an_unthreaded_read() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let reply = thread_reply(event_id!("$reply:example.org"), room(), alice(), root_a());
	let reply: PduEvent = from_value(reply)?;
	let position = Arc::new(AtomicU64::new(0));
	let (started, reading) = channel();
	let receipt = async |thread: ReceiptThread| {
		services
			.pusher
			.reset_notification_counts_for_thread(user(), room(), None, &thread)
			.await;
	};

	receipt(ReceiptThread::Unthreaded).await;

	let reader = services.server.runtime().spawn_blocking({
		let (services, position) = (services.clone(), Arc::downgrade(&position));

		move || {
			started.send(()).ok();
			first_unread(&services, &reply, &position)
		}
	});

	reading.await.expect("the reader starts");

	for _ in 0..READ_ROUNDS {
		let reply_position = *services.globals.next_count();

		receipt(ReceiptThread::Thread(root_a().to_owned())).await;
		receipt(ReceiptThread::Main).await;
		position.store(reply_position, Ordering::Release);

		receipt(ReceiptThread::Unthreaded).await;
	}

	drop(position);

	assert_eq!(reader.await?, None, "a read reply was reported unread at this position");

	Ok(())
}

/// Asks whether the reply is read until it is not, and returns that position.
///
/// The test publishes a position only once the reply is read at it. The search
/// ends with `None` when the test drops the position, however the test ends.
fn first_unread(
	services: &Services,
	reply: &PduEvent,
	position: &Weak<AtomicU64>,
) -> Option<u64> {
	let published = || {
		position
			.upgrade()
			.map(|position| position.load(Ordering::Acquire))
	};

	let read = |&position: &u64| {
		let read = services
			.pusher
			.notification_read(user(), reply, position);

		services.server.runtime().block_on(read)
	};

	from_fn(published).find(|position| !read(position))
}

/// A self-membership update resets its sender's counts through itself, and
/// push, which targets the sender for it, counts nothing for them.
///
/// The sender's rules notify on membership events, yet no rule matches an
/// event its user sent, so the append's push never takes the sender's counters.
#[tokio::test]
async fn a_self_membership_update_resets_its_sender_and_counts_nothing() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let room = room_id!("!rename:localhost");
	let sender = user_id!("@sender:localhost");

	services
		.users
		.create(sender, Some("password"), None)
		.await?;

	invite(services, room, sender, user_id!("@member:localhost")).await?;
	notify_on_member_events(services, sender).await?;
	pusher
		.db
		.userroomid_notificationcount
		.put((sender, room), 3_u64);

	let state_lock = services.state.mutex.lock(room).await;
	let update = services
		.timeline
		.build_and_append_pdu(renamed(sender, Some("Renamed")), sender, room, &state_lock)
		.await?;

	let count = services
		.timeline
		.get_pdu_count(&update)
		.await?
		.into_unsigned();

	assert_eq!(pusher.notification_count(sender, room).await, 0, "reset, and not counted");
	assert_eq!(
		pusher
			.last_notification_read(sender, room)
			.await?,
		count,
		"reset through it"
	);

	Ok(())
}

/// A redactor with a notification for its target has it refunded after its
/// own reset, once the append released its counters.
///
/// The reset alone zeroes both counts, so the deleted notification record is
/// what shows the refund ran; a refund waiting on counters the append still
/// held would never finish.
#[tokio::test]
async fn a_redactors_refund_follows_its_reset() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let Data {
		userroomid_notificationcount: notifications,
		userroomid_highlightcount: highlights,
		useridcount_notification: records,
		..
	} = &pusher.db;

	let room = room_id!("!refund:localhost");
	let sender = user_id!("@redactor:localhost");

	invite(services, room, sender, user_id!("@member:localhost")).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let target = json!({ "msgtype": "m.text", "body": "Mention" });
	let target = send(services, room, sender, target, &state_lock).await?;
	let target_id = services.timeline.get_pdu_id(&target).await?;
	let count = target_id.pdu_count().into_unsigned();
	let highlight = Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes));
	let actions = [Action::Notify, highlight].into_iter().collect();
	let notified = Notified {
		ts: 0,
		sroomid: PduId::from(target_id).shortroomid,
		tag: None,
		actions,
	};

	notifications.put((sender, room), 1_u64);
	highlights.put((sender, room), 1_u64);
	records.put((sender, count), Json(notified));

	let redaction = Redaction {
		room,
		sender,
		target: &target,
		content: json!({ "redacts": target }),
	};

	timeout(APPEND_TIMEOUT, redact(services, redaction, &state_lock))
		.await
		.expect("the refund ran after the append released its counters")?;

	let record = records.qry(&(sender, count)).await;

	assert_eq!(pusher.notification_count(sender, room).await, 0, "the count stays cleared");
	assert_eq!(pusher.highlight_count(sender, room).await, 0, "and the highlights");
	assert!(record.is_err(), "the notification is refunded");

	Ok(())
}

impl Wake for AtCommit {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self { services, room, sender, event, .. } = &**self;
		let pusher = &services.pusher;
		let counter = (room.clone(), sender.clone());
		let roomuser = serialize_to_vec((room, sender)).expect("a room and user key");
		let userroom = serialize_to_vec((sender, room)).expect("a user and room key");
		let mapping = services.db["eventid_pduid"].get_blocking(event.as_bytes());
		let read = |map: &str, key: &[u8]| services.db[map].get_blocking(key);
		let stamp = read("roomuserid_lastnotificationread", &roomuser)
			.deserialized()
			.ok();

		let count = read("userroomid_notificationcount", &userroom)
			.deserialized()
			.ok();

		let marker = read("roomuserid_privateread", &roomuser)
			.deserialized()
			.ok()
			.map(|(position, _): (u64, Option<u64>)| position);

		let held = pusher
			.notification_increment_mutex
			.try_lock(&counter)
			.is_err();

		let seen = Seen {
			mapped: mapping.is_ok(),
			stamp,
			count,
			marker,
			held,
			queued: queued(services, sender, room),
		};

		if let Ok(pdu_id) = mapping {
			pusher.queue_suppressed_push(sender, PUSHKEY, room, RawPduId::from(&*pdu_id));
		}

		self.seen.set(seen).ok();
	}
}

fn seed_counts(
	Data {
		userroomid_notificationcount: notifications,
		userroomid_highlightcount: highlights,
		roomuserid_lastnotificationread: last_reads,
		..
	}: &Data,
	user: &UserId,
	room: &RoomId,
	root: &EventId,
) {
	notifications.put((user, room), 3_u64);
	notifications.put((user, room, root), 2_u64);
	highlights.put((user, room), 1_u64);
	highlights.put((user, room, root), 1_u64);
	last_reads.put((room, user, root), 1_u64);
	last_reads.put((room, user, UNTHREADED), 1_u64);
}

fn queued(services: &Services, user: &UserId, room: &RoomId) -> Vec<RawPduId> {
	services
		.pusher
		.suppressed_for_pushkey(user, PUSHKEY)
		.filter(|(queued_room, _)| queued_room == room)
		.map(|(_, pdu_id)| pdu_id)
		.collect()
}

async fn notify_on_member_events(services: &Services, user: &UserId) -> Result {
	let event = PushRulesEvent {
		content: PushRulesEventContent {
			global: notifying_member_events(Ruleset::server_default(user)),
		},
	};

	let event_type = GlobalAccountDataEventType::PushRules
		.to_string()
		.into();

	services
		.account_data
		.update(None, user, event_type, &to_value(event)?)
		.await
}

fn notifying_member_events(mut ruleset: Ruleset) -> Ruleset {
	ruleset
		.set_actions(RuleKind::Override, ".m.rule.member_event", once(Action::Notify).collect())
		.expect("a predefined rule");

	ruleset
}

async fn has_pusher(services: &Services, user: &UserId, pushkey: &str) -> bool {
	services
		.pusher
		.get_pusher(user, pushkey)
		.await
		.is_ok()
}

/// The one device each of the pusher tests' users registers from.
///
/// The tests name two users, Alice and Bob, so any user but Alice is Bob.
fn device_for(user: &UserId) -> &'static DeviceId {
	if user == alice() {
		device_id!("ALICEDEVICE")
	} else {
		device_id!("BOBDEVICE")
	}
}
