use std::{fmt::Debug, iter::once, sync::Arc};

use ruma::{
	EventId, RoomId, UserId, event_id,
	push::{Action, HighlightTweakValue, Tweak},
	room_id, user_id,
};
use serde::Serialize;
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_database::{Deserialized, Json, Map};
use tuwunel_matrix::pdu::{Count, PduId, RawPduId};

use super::{Redacted, Refund, Replies, Scope};
use crate::{
	Services,
	pusher::{Data, Notified, Service},
	test_utils::fixture,
};

const SHORTROOMID: u64 = 1;

/// Redacting an unread thread reply lowers the thread count once.
///
/// A second redaction finds no record and changes nothing. A reply behind
/// the thread's stamp was already cleared by the thread receipt.
#[tokio::test]
async fn redaction_uncounts_an_unread_thread_reply_once() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let pusher = &fixture.services.pusher;
	let Data {
		useridcount_notification: notified,
		userroomid_notificationcount: notifications,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let (user, room_id, root) = ids();
	let thread = (user, room_id, root);

	notifications.put(thread, 2_u64);
	last_reads.put((room_id, user, root), 15_u64);
	notify(notified, user, 10, &[Action::Notify]);
	notify(notified, user, 20, &[Action::Notify]);

	for (count, expected) in [(20, 1), (20, 1), (10, 1)] {
		refund_one(&fixture.services, user, redacted(room_id, count, Some(root)), None).await;

		assert_eq!(stored(notifications, thread).await?, expected, "after {count}");
	}

	for count in [10_u64, 20] {
		assert!(notified.qry(&(user, count)).await.is_err(), "record {count} kept");
	}

	Ok(())
}

/// Refunds one member as a redaction does: prepared before its locks and
/// staged under them.
///
/// `redaction_count` is the redaction's position when push counted it in the
/// thread.
async fn refund_one(
	services: &Services,
	user: &UserId,
	redacted: Redacted<'_>,
	redaction_count: Option<u64>,
) {
	let pusher = &services.pusher;
	let root = pusher
		.thread_root_count(redacted.thread_root)
		.await;

	let refund = prepare_one(pusher, user, Redacted { root, ..redacted }).await;

	stage_one(pusher, &refund, redaction_count).await;
}

/// Prepares one member's refund of `redacted`, reading as `prepare_refund`
/// does.
///
/// When the member has no record, this helper still returns a refund, unlike
/// `prepare_refund`. Its candidate list is empty, so staging it writes nothing.
async fn prepare_one(pusher: &Service, user: &UserId, redacted: Redacted<'_>) -> Refund {
	let candidates = pusher
		.candidate(user.to_owned(), redacted)
		.await
		.into_iter()
		.collect();

	Refund {
		room_id: redacted.room_id.to_owned(),
		shortroomid: redacted.shortroomid,
		count: redacted.count,
		thread_root: redacted.thread_root.map(ToOwned::to_owned),
		root: redacted.root,
		candidates,
	}
}

/// Stages and commits a refund under the counter locks it names.
///
/// `redaction_count` is the redaction's position when push counted it in the
/// thread.
async fn stage_one(pusher: &Service, refund: &Refund, redaction_count: Option<u64>) {
	let counters = pusher
		.lock_counter_classes(refund.notified(), refund.highlighted())
		.await;

	let scope = Scope {
		counters: &counters,
		redacted: refund.redacted(),
		redaction_count,
	};

	pusher
		.stage_candidates(pusher.db.db.txn(), scope, refund)
		.await
		.execute();
}

/// A room event past the room's stamp comes off both room counters.
///
/// A thread reply with no thread stamp that is past the room's stamp comes
/// off the thread count, since no receipt can have cleared it.
#[tokio::test]
async fn redaction_uncounts_room_counts_past_the_room_stamp() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let pusher = &fixture.services.pusher;
	let Data {
		useridcount_notification: notified,
		userroomid_notificationcount: notifications,
		userroomid_highlightcount: highlights,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let (user, room_id, root) = ids();
	let (room, thread) = ((user, room_id), (user, room_id, root));
	let highlight = Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes));

	notifications.put(room, 1_u64);
	highlights.put(room, 1_u64);
	notifications.put(thread, 1_u64);
	last_reads.put((room_id, user), 15_u64);
	notify(notified, user, 20, &[Action::Notify, highlight]);
	notify(notified, user, 30, &[Action::Notify]);

	for redaction in [redacted(room_id, 20, None), redacted(room_id, 30, Some(root))] {
		refund_one(&fixture.services, user, redaction, None).await;
	}

	assert_eq!(stored(notifications, room).await?, 0);
	assert_eq!(stored(highlights, room).await?, 0);
	assert_eq!(stored(notifications, thread).await?, 0);

	Ok(())
}

/// A thread reply behind a main-timeline receipt is judged by later replies.
///
/// An unthreaded receipt at 25 cleared the thread and deleted its stamp,
/// and a main-timeline receipt at 40 then moved the room stamp past the
/// replies. The cleared reply at 20 stays out of the count, which the two
/// later notifying replies account for, and each of those comes off in
/// turn. A reply that only highlighted, a notifying reaction to the root,
/// and a notifying event outside the thread are not counted.
#[tokio::test]
async fn redaction_behind_a_main_receipt_counts_later_replies() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let Data {
		useridcount_notification: notified,
		userroomid_notificationcount: notifications,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let (user, room_id, root) = ids();
	let thread = (user, room_id, root);
	let root_count = 10;
	let (notifies, highlights) =
		([Action::Notify], [Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes))]);

	let relations = [
		(20, event_id!("$first:localhost"), "m.thread", &notifies),
		(30, event_id!("$second:localhost"), "m.thread", &notifies),
		(35, event_id!("$third:localhost"), "m.thread", &notifies),
		(36, event_id!("$reaction:localhost"), "m.annotation", &notifies),
		(37, event_id!("$mention:localhost"), "m.thread", &highlights),
	];

	let text = json!({ "msgtype": "m.text", "body": "root" });
	store_pdu(services, room_id, root_count, root, &text);

	for (count, event_id, rel_type, actions) in relations {
		store_reply(services, (root, root_count), (event_id, count), rel_type, actions);
	}

	notify(notified, user, 45, &[Action::Notify]);
	notifications.put(thread, 2_u64);
	last_reads.put((room_id, user), 40_u64);

	for (count, expected) in [(20, 2), (30, 1), (35, 0)] {
		refund_one(&fixture.services, user, redacted(room_id, count, Some(root)), None).await;

		assert_eq!(stored(notifications, thread).await?, expected, "after {count}");
	}

	Ok(())
}

/// A reply walk cut short by the row budget keeps the count it could not settle.
///
/// With a three-row budget, a highlighted reply followed by four or by
/// exactly three notifying but unhighlighted replies keeps its highlight,
/// since the rows read reach no verdict. Two later replies clear the
/// highlight, and a redaction that also replies in the thread leaves that
/// outcome unchanged, because its own row spends none of the budget. A
/// redaction whose own reply raised the highlight is a later reply that
/// raised it, so the highlight it may account for stays.
#[tokio::test]
async fn redaction_keeps_a_count_the_reply_budget_cannot_settle() -> Result {
	let config = Figment::new().merge(("rooms.redaction.thread_latest_reply_search_limit", 3));

	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let Data {
		userroomid_highlightcount: highlights,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let (user, room_id, long_root) = ids();
	let exact_root = event_id!("$exact:localhost");
	let short_root = event_id!("$short:localhost");
	let notifies = [Action::Notify];
	let highlight =
		[Action::Notify, Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes))];

	// (root, root count, highlighted reply, later replies, highlights left)
	let text = json!({ "msgtype": "m.text", "body": "root" });
	let threads = [
		(long_root, 10, 20, [30, 31, 32, 33].as_slice(), 1),
		(exact_root, 50, 60, [70, 71, 72].as_slice(), 1),
		(short_root, 80, 90, [100, 101].as_slice(), 0),
	];

	for (root, root_count, highlighted, later, _) in threads {
		store_pdu(services, room_id, root_count, root, &text);
		highlights.put((user, room_id, root), 1_u64);

		let later = later
			.iter()
			.map(|&count| (count, notifies.as_slice()));

		for (count, actions) in once((highlighted, highlight.as_slice())).chain(later) {
			let event_id = EventId::parse(format!("$reply{count}:localhost")).expect("reply id");

			store_reply(services, (root, root_count), (&event_id, count), "m.thread", actions);
		}
	}

	let own_root = event_id!("$own:localhost");

	store_pdu(services, room_id, 110, own_root, &text);
	highlights.put((user, room_id, own_root), 1_u64);

	for (count, event_id, actions) in [
		(120, event_id!("$reply120:localhost"), highlight.as_slice()),
		(130, event_id!("$reply130:localhost"), notifies.as_slice()),
		(131, event_id!("$reply131:localhost"), notifies.as_slice()),
	] {
		store_reply(services, (own_root, 110), (event_id, count), "m.thread", actions);
	}

	// The redaction's own reply is not yet committed when its refund reads.
	notify(&pusher.db.useridcount_notification, user, 132, &notifies);

	let raising_root = event_id!("$raising:localhost");

	store_pdu(services, room_id, 160, raising_root, &text);
	highlights.put((user, room_id, raising_root), 1_u64);

	for (count, event_id, actions) in [
		(170, event_id!("$reply170:localhost"), highlight.as_slice()),
		(180, event_id!("$reply180:localhost"), notifies.as_slice()),
	] {
		store_reply(services, (raising_root, 160), (event_id, count), "m.thread", actions);
	}

	notify(&pusher.db.useridcount_notification, user, 182, &highlight);

	last_reads.put((room_id, user), 200_u64);

	for (root, _, highlighted, _, expected) in threads {
		refund_one(services, user, redacted(room_id, highlighted, Some(root)), None).await;

		let count = stored(highlights, (user, room_id, root)).await?;

		assert_eq!(count, expected, "after {highlighted}");
	}

	refund_one(services, user, redacted(room_id, 120, Some(own_root)), Some(132)).await;

	let count = stored(highlights, (user, room_id, own_root)).await?;

	assert_eq!(count, 0, "the redaction's own row is read without using the budget");

	refund_one(services, user, redacted(room_id, 170, Some(raising_root)), Some(182)).await;

	let count = stored(highlights, (user, room_id, raising_root)).await?;

	assert_eq!(count, 1, "a redaction whose reply raised the highlight keeps it");

	Ok(())
}

/// A refund lowering only a highlight counter holds the notification lock too.
///
/// A receipt resets both counters and moves the stamps under the notification
/// lock, so a member whose record raised only the highlight counter is locked
/// in the notification class as well, which staging asserts.
#[tokio::test]
async fn a_highlight_only_refund_holds_the_notification_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let Data {
		useridcount_notification: notified,
		userroomid_highlightcount: highlights,
		..
	} = &fixture.services.pusher.db;

	let (user, room_id, _) = ids();
	let room = (user, room_id);
	let highlight = Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes));

	highlights.put(room, 1_u64);
	notify(notified, user, 20, &[highlight]);
	refund_one(&fixture.services, user, redacted(room_id, 20, None), None).await;

	assert_eq!(stored(highlights, room).await?, 0, "the highlight refunded");
	assert!(notified.qry(&(user, 20_u64)).await.is_err(), "its record gone");

	Ok(())
}

/// A walk read before the counter's lock reaches one past the value it read.
///
/// An unthreaded receipt at 25 cleared the reply at 20, and the reply at 30
/// raised the thread's count to one. The walk reads one; the test then raises
/// the count to two, as the redaction's own increment would under the lock,
/// and the prefetched walk still settles it: one later reply, fewer than two,
/// so the count drops.
#[tokio::test]
async fn redaction_walks_to_one_past_the_count_read_before_its_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let Data {
		useridcount_notification: notified,
		userroomid_notificationcount: notifications,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let (user, room_id, root) = ids();
	let thread = (user, room_id, root);
	let text = json!({ "msgtype": "m.text", "body": "root" });
	let later = event_id!("$later:localhost");

	store_pdu(services, room_id, 10, root, &text);
	store_reply(services, (root, 10), (later, 30), "m.thread", &[Action::Notify]);
	notify(notified, user, 20, &[Action::Notify]);
	last_reads.put((room_id, user), 25_u64);
	notifications.put(thread, 1_u64);

	let redacted = Redacted {
		root: Some(Count::Normal(10)),
		..redacted(room_id, 20, Some(root))
	};

	let refund = prepare_one(pusher, user, redacted).await;

	notifications.put(thread, 2_u64);
	stage_one(pusher, &refund, None).await;

	assert_eq!(stored(notifications, thread).await?, 1, "the walk settled the higher count");

	Ok(())
}

/// A thread reply the member has not read past in the room is refunded unwalked.
///
/// With no room stamp, and then with one behind the reply, no receipt has
/// cleared the count since the reply, so staging refunds it and preparation
/// walks none of the later replies. A main-timeline receipt moving the room
/// stamp past the reply between preparation and staging keeps the count, one
/// too high. A room stamp that fails to read, or one at the reply, is walked.
#[tokio::test]
async fn an_unread_thread_reply_refunds_without_a_walk() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let Data {
		userroomid_notificationcount: notifications,
		roomuserid_lastnotificationread: last_reads,
		..
	} = &pusher.db;

	let (user, room_id, root) = ids();
	let thread = (user, room_id, root);
	let text = json!({ "msgtype": "m.text", "body": "root" });

	store_pdu(services, room_id, 10, root, &text);

	for (count, event_id) in [
		(20, event_id!("$reply20:localhost")),
		(30, event_id!("$reply30:localhost")),
		(40, event_id!("$reply40:localhost")),
		(50, event_id!("$reply50:localhost")),
	] {
		store_reply(services, (root, 10), (event_id, count), "m.thread", &[Action::Notify]);
	}

	notifications.put(thread, 4_u64);

	let reply = |count| Redacted {
		root: Some(Count::Normal(10)),
		..redacted(room_id, count, Some(root))
	};

	let prepared = async |count, replies: Replies| {
		let refund = prepare_one(pusher, user, reply(count)).await;
		let walks = refund
			.candidates
			.iter()
			.map(|candidate| candidate.notifications);

		assert!(walks.eq([Some(replies)]), "{count} not prepared {replies:?}");
		refund
	};

	stage_one(pusher, &prepared(20, Replies::Unwalked).await, None).await;

	assert_eq!(stored(notifications, thread).await?, 3, "no room stamp");

	last_reads.put((room_id, user), 25_u64);
	stage_one(pusher, &prepared(30, Replies::Unwalked).await, None).await;

	assert_eq!(stored(notifications, thread).await?, 2, "a room stamp behind");

	let refund = prepared(40, Replies::Unwalked).await;

	// A main-timeline receipt after preparation moves only the room stamp.
	last_reads.put((room_id, user), 45_u64);
	stage_one(pusher, &refund, None).await;

	assert_eq!(stored(notifications, thread).await?, 2, "a room stamp passing it");

	// A stamp shorter than a count fails to decode, which is not its absence.
	last_reads.put_raw((room_id, user), [0_u8; 4]);
	prepared(50, Replies::Raised(0)).await;

	last_reads.put((room_id, user), 50_u64);
	stage_one(pusher, &prepared(50, Replies::Raised(0)).await, None).await;

	assert_eq!(stored(notifications, thread).await?, 1, "a room stamp at it");

	Ok(())
}

fn ids() -> (&'static UserId, &'static RoomId, &'static EventId) {
	(
		user_id!("@alice:localhost"),
		room_id!("!room:localhost"),
		event_id!("$root:localhost"),
	)
}

fn notify(notified: &Arc<Map>, user: &UserId, count: u64, actions: &[Action]) {
	let record = Notified {
		ts: 0,
		sroomid: SHORTROOMID,
		tag: None,
		actions: actions.into(),
	};

	notified.put((user, count), Json(record));
}

fn redacted<'a>(
	room_id: &'a RoomId,
	count: u64,
	thread_root: Option<&'a EventId>,
) -> Redacted<'a> {
	Redacted {
		room_id,
		shortroomid: SHORTROOMID,
		count,
		thread_root,
		root: None,
	}
}

/// A counter's stored value, zero when absent.
///
/// Any other read error fails the test rather than reading as zero.
async fn stored<K>(counter: &Arc<Map>, key: K) -> Result<u64>
where
	K: Serialize + Debug,
{
	counter
		.qry(&key)
		.await
		.deserialized()
		.optional()
		.map(Option::unwrap_or_default)
}

/// Store a reply to a root where the relation walk reads it.
///
/// The relation row and the user's notification record are written with it.
fn store_reply(
	services: &Services,
	(root, root_count): (&EventId, u64),
	(event_id, count): (&EventId, u64),
	rel_type: &str,
	actions: &[Action],
) {
	let (user, room_id, _) = ids();
	let content = json!({
		"msgtype": "m.text", "body": "reply",
		"m.relates_to": { "rel_type": rel_type, "event_id": root },
	});

	store_pdu(services, room_id, count, event_id, &content);
	services
		.pdu_metadata
		.add_relation(Count::Normal(count), Count::Normal(root_count));

	notify(&services.pusher.db.useridcount_notification, user, count, actions);
}

/// Store an event where the timeline and the relation walk read it.
///
/// Only the event-id and PDU rows are written, as backfill would; the
/// caller adds any relation.
fn store_pdu(
	services: &Services,
	room_id: &RoomId,
	count: u64,
	event_id: &EventId,
	content: &Value,
) {
	let pdu_id: RawPduId = PduId {
		shortroomid: SHORTROOMID,
		count: Count::Normal(count),
	}
	.into();

	let pdu = json!({
		"type": "m.room.message", "event_id": event_id, "room_id": room_id,
		"sender": "@bob:localhost", "origin_server_ts": 1, "depth": 1,
		"hashes": { "sha256": "hash" }, "prev_events": [], "auth_events": [],
		"content": content,
	});

	services.db["eventid_pduid"].insert(event_id.as_bytes(), pdu_id.as_bytes());
	services.db["pduid_pdu"].raw_put(pdu_id, Json(&pdu));
}
