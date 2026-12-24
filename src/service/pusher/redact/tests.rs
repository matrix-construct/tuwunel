use std::{fmt::Debug, sync::Arc};

use ruma::{
	EventId, RoomId, UserId, event_id,
	events::receipt::ReceiptThread,
	push::{Action, HighlightTweakValue, Tweak},
	room_id, user_id,
};
use serde::Serialize;
use tuwunel_core::{Result, config::Figment, utils::result::NotFound};
use tuwunel_database::{Deserialized, Json, Map};

use super::Refund;
use crate::{
	pusher::{Data, Notified, Reset, Service, notification::UNTHREADED},
	test_utils::fixture,
};

type Redacted<'a> = (u64, Option<&'a EventId>);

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

	assert_refunds(pusher, thread, &[(20, 1), (20, 1), (10, 1)]).await?;

	for count in [10_u64, 20] {
		assert!(notified.qry(&(user, count)).await.is_err(), "record {count} kept");
	}

	Ok(())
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

	for redacted in [(20, None), (30, Some(root))] {
		refund_one(pusher, user, room_id, redacted).await;
	}

	assert_eq!(stored(notifications, room).await?, 0);
	assert_eq!(stored(highlights, room).await?, 0);
	assert_eq!(stored(notifications, thread).await?, 0);

	Ok(())
}

/// A refund lowering only a highlight counter holds the notification lock too.
///
/// A receipt resets both counters and moves the stamps under the notification
/// lock, so a member whose record raised only the highlight counter is locked
/// in the notification class as well. Staging asserts it.
#[tokio::test]
async fn a_highlight_only_refund_holds_the_notification_lock() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let pusher = &fixture.services.pusher;
	let Data {
		useridcount_notification: notified,
		userroomid_highlightcount: highlights,
		..
	} = &pusher.db;

	let (user, room_id, _) = ids();
	let room = (user, room_id);
	let highlight = Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes));

	highlights.put(room, 1_u64);
	notify(notified, user, 20, &[highlight]);
	refund_one(pusher, user, room_id, (20, None)).await;

	assert_eq!(stored(highlights, room).await?, 0, "the highlight refunded");
	assert!(notified.qry(&(user, 20_u64)).await.is_err(), "its record gone");

	Ok(())
}

/// A redacted thread reply comes off the thread's count when it is later than
/// the thread's last reset.
///
/// An unthreaded reset at 25 clears the thread. The main-timeline ones at 40 and
/// 45 move the room's stamp past later replies without clearing them, one of
/// them between a refund's preparation and its staging. A reset of the thread
/// itself at 50 clears it again. A member whose only reset is a main-timeline
/// one never cleared the thread.
#[tokio::test]
async fn a_redacted_thread_reply_is_judged_by_its_threads_last_reset() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let pusher = &fixture.services.pusher;
	let Data {
		useridcount_notification: notified,
		userroomid_notificationcount: notifications,
		..
	} = &pusher.db;

	let (user, room_id, root) = ids();
	let thread = (user, room_id, root);

	notify_each(notified, user, &[20, 30, 35, 42, 47, 60]);

	reset(pusher, user, room_id, (&ReceiptThread::Unthreaded, 25)).await;
	notifications.put(thread, 3_u64);
	reset(pusher, user, room_id, (&ReceiptThread::Main, 40)).await;

	let refund = prepare_one(pusher, user, room_id, (42, Some(root))).await;

	reset(pusher, user, room_id, (&ReceiptThread::Main, 45)).await;
	stage_one(pusher, &refund).await;

	assert_eq!(stored(notifications, thread).await?, 2, "42, prepared before the last reset");

	assert_refunds(pusher, thread, &[(20, 2), (30, 1), (35, 0)]).await?;

	reset(pusher, user, room_id, (&ReceiptThread::Thread(root.to_owned()), 50)).await;
	notifications.put(thread, 1_u64);

	assert_refunds(pusher, thread, &[(47, 1), (60, 0)]).await?;

	let other = user_id!("@bob:localhost");
	let thread = (other, room_id, root);

	notify(notified, other, 30, &[Action::Notify]);
	notifications.put(thread, 1_u64);
	reset(pusher, other, room_id, (&ReceiptThread::Main, 40)).await;
	assert_refunds(pusher, thread, &[(30, 0)]).await
}

/// A thread reply behind a room stamp of unknown origin stays counted.
///
/// Up to v2.1.1 a main-timeline receipt moved the room's stamp and kept nothing
/// aside, so such a stamp may or may not have cleared the thread. The next
/// main-timeline reset keeps it as it stands, which changes nothing for the
/// replies before it. A later reply comes off.
#[tokio::test]
async fn a_stamp_from_before_the_kept_row_keeps_older_replies() -> Result {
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

	notify_each(notified, user, &[30, 31, 45]);

	notifications.put(thread, 2_u64);
	last_reads.put((room_id, user), 40_u64);
	assert_refunds(pusher, thread, &[(30, 2)]).await?;

	reset(pusher, user, room_id, (&ReceiptThread::Main, 50)).await;

	assert_refunds(pusher, thread, &[(31, 2), (45, 1)]).await
}

/// An unthreaded reset drops the kept stamp, and the room's stamp again dates
/// the threads' last reset.
///
/// Sync's read of the thread stamps leaves the kept one out. A room stamp that
/// cannot be read leaves a redacted reply counted, and a main-timeline reset does
/// not copy it aside.
#[tokio::test]
async fn an_unthreaded_reset_drops_the_kept_row() -> Result {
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
	let kept = (room_id, user, UNTHREADED);

	notify_each(notified, user, &[50, 80]);
	reset(pusher, user, room_id, (&ReceiptThread::Unthreaded, 25)).await;
	reset(pusher, user, room_id, (&ReceiptThread::Thread(root.to_owned()), 30)).await;
	reset(pusher, user, room_id, (&ReceiptThread::Main, 40)).await;

	let threads = pusher
		.thread_last_notification_reads(user, room_id)
		.await;

	assert!(<&EventId>::try_from(UNTHREADED).is_err(), "its key names no thread");
	assert_eq!(stored(last_reads, kept).await?, 25, "the unthreaded stamp kept");
	assert!(threads.into_iter().eq([(root.to_owned(), 30)]), "only the thread's stamp read");

	reset(pusher, user, room_id, (&ReceiptThread::Unthreaded, 60)).await;
	notifications.put(thread, 1_u64);

	assert!(last_reads.qry(&kept).await.is_missing(), "the kept stamp dropped");

	// The reply at 50 was cleared at 60.
	assert_refunds(pusher, thread, &[(50, 1)]).await?;

	// A stamp shorter than a count fails to decode, which is not its absence.
	last_reads.put_raw((room_id, user), [0_u8; 4]);
	assert_refunds(pusher, thread, &[(80, 1)]).await?;
	reset(pusher, user, room_id, (&ReceiptThread::Main, 70)).await;

	assert!(
		last_reads.qry(&kept).await.is_missing(),
		"nothing kept from an unreadable stamp"
	);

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
		sroomid: 1,
		tag: None,
		actions: actions.into(),
	};

	notified.put((user, count), Json(record));
}

/// Refunds each reply of the thread in turn, asserting the thread's count after
/// each.
///
/// Each pair is the reply's count in the timeline and the count left.
async fn assert_refunds(
	pusher: &Service,
	thread @ (user, room_id, root): (&UserId, &RoomId, &EventId),
	refunds: &[(u64, u64)],
) -> Result {
	for &(count, expected) in refunds {
		refund_one(pusher, user, room_id, (count, Some(root))).await;

		let left = stored(&pusher.db.userroomid_notificationcount, thread).await?;

		assert_eq!(left, expected, "after {count}");
	}

	Ok(())
}

/// Refunds one member as a redaction does.
///
/// The refund is prepared before its locks and staged under them.
async fn refund_one(pusher: &Service, user: &UserId, room_id: &RoomId, redacted: Redacted<'_>) {
	let refund = prepare_one(pusher, user, room_id, redacted).await;

	stage_one(pusher, &refund).await;
}

/// Prepares one member's refund, reading as `prepare_refund` does.
///
/// When the member has no record, this helper still returns a refund, unlike
/// `prepare_refund`. Its candidate list is empty, so staging it writes nothing.
async fn prepare_one(
	pusher: &Service,
	user: &UserId,
	room_id: &RoomId,
	(count, thread_root): Redacted<'_>,
) -> Refund {
	let candidates = pusher
		.candidate(user.to_owned(), count)
		.await
		.into_iter()
		.collect();

	Refund {
		room_id: room_id.to_owned(),
		count,
		thread_root: thread_root.map(ToOwned::to_owned),
		candidates,
	}
}

async fn stage_one(pusher: &Service, refund: &Refund) {
	let counters = pusher
		.lock_counter_classes(refund.notified(), refund.highlighted())
		.await;

	pusher
		.stage_refund(pusher.db.db.txn(), &counters, refund)
		.await
		.execute();
}

/// A counter's stored value, zero when absent.
///
/// Any other read error fails the test rather than reading as zero.
#[tracing::instrument(level = "trace", skip_all)]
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

fn notify_each(notified: &Arc<Map>, user: &UserId, counts: &[u64]) {
	for &count in counts {
		notify(notified, user, count, &[Action::Notify]);
	}
}

async fn reset(
	pusher: &Service,
	user_id: &UserId,
	room_id: &RoomId,
	(thread, stamp): (&ReceiptThread, u64),
) {
	let reset = Reset { user_id, room_id, thread, stamp };
	let counters = pusher
		.lock_counters([(room_id.to_owned(), user_id.to_owned())])
		.await;

	pusher
		.stage_reset(pusher.db.db.txn(), &counters, reset)
		.await
		.execute();
}
