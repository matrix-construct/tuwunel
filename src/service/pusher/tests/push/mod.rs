//! The append evaluates an event's push before taking its count, stages the
//! push in the event's write under its recipients' counter locks, and wakes
//! the push's senders after that write.

mod crash;
mod departure;

use std::{
	iter::once,
	ops::RangeInclusive,
	pin::{Pin, pin},
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
	time::Duration,
};

use futures::StreamExt;
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
	api::error::ErrorKind,
	events::{
		GlobalAccountDataEventType, StateEventType, TimelineEventType,
		push_rules::{PushRulesEvent, PushRulesEventContent},
		receipt::ReceiptThread,
		room::member::{MembershipState, RoomMemberEventContent},
	},
	push::{Action, Actions, HighlightTweakValue, RuleKind, Ruleset, Tweak},
	room_id,
	serde::Raw,
	user_id,
};
use serde_json::{Value as JsonValue, from_value, json, to_value};
use tokio::time::sleep;
use tuwunel_core::{Result, config::Figment, utils::stream::TryIgnore};
use tuwunel_database::{Deserialized, Json, serialize_to_vec};
use tuwunel_matrix::pdu::{PduBuilder, PduEvent, RawPduId};

use super::{AtCommit, queued};
use crate::{
	Services,
	rooms::timeline::RoomMutexGuard,
	sending::{Destination, SendingEvent},
	test_utils::{Redaction, fixture, invite, poll_once, redact, released_after, send},
};

/// What a watcher saw when the write carrying its key first notified it.
#[derive(Debug)]
struct Seen {
	/// Whether the event's id mapping, written with its row, was readable.
	mapped: bool,

	/// The recipient's room notification and highlight counts.
	counts: (Option<u64>, Option<u64>),

	/// Whether the recipient's notification was recorded at the event.
	recorded: bool,

	/// Whether the recipient's HTTP pusher had the event queued.
	alerted: bool,

	/// Whether the sender's pusher had a badge queued after the event.
	badged: bool,

	/// Whether the recipient's two counters were held.
	locked: bool,

	/// Whether the event's count had yet to retire.
	unretired: bool,

	/// Whether any email or sender wake had been sent.
	woken: bool,
}

/// Records, as its watcher first notifies, which of an event's push writes
/// the write that notified it carried, and what was held and sent by then.
struct AtPush {
	services: Arc<Services>,
	room: OwnedRoomId,
	sender: OwnedUserId,
	recipient: OwnedUserId,
	event: OwnedEventId,
	seen: OnceLock<Seen>,
}

/// Records, as the room's installed state is written, whether the event's
/// count had yet to retire.
struct AtInstall {
	services: Arc<Services>,
	event: OwnedEventId,
	unretired: OnceLock<bool>,
}

/// A queue row's key and value.
type QueueRow = (Vec<u8>, Vec<u8>);

const ADDRESS: &str = "bob@example.org";
const RECIPIENT_HTTP: &str = "bob-http";
const SENDER_HTTP: &str = "alice-http";
const BROKEN: &str = "broken";

/// Polls before a future is taken to wait on a guard for good.
const SETTLE_POLLS: usize = 32;

/// Between polls, time for reads on the database pool to finish.
const SETTLE_PAUSE: Duration = Duration::from_millis(2);

/// An event's push rides its write, under the recipient's counter locks and
/// before its count retires: counts, record, alert and the sender's badge.
///
/// Its wakes follow the write: none is sent at it, and after it one per row
/// and the recipient's email wake, whose frontier lies at or above the older
/// notification and below the event's, so a cursor it starts mails the event
/// and nothing before it.
#[tokio::test]
async fn an_events_push_rides_its_write_and_wakes_after_it() -> Result {
	let Some(fixture) = fixture(mail()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!push:localhost"), alice(), bob());

	room_with(services, room, alice, &[bob]).await?;
	http_pusher(services, alice, SENDER_HTTP);
	http_pusher(services, bob, RECIPIENT_HTTP);
	email_pusher(services, bob, ADDRESS);

	let state_lock = services.state.mutex.lock(room).await;
	let older = send(services, room, alice, mention(bob), &state_lock).await?;
	let older = services
		.timeline
		.get_pdu_count(&older)
		.await?
		.into_unsigned();

	services.sending.take_dispatched().for_each(drop);
	services.pusher.take_email_wakes().for_each(drop);

	let (pdu, json) = build(services, message(mention(bob))?, alice, room, &state_lock).await?;
	let probe = || Arc::new(AtPush::new(services, room, alice, bob, &pdu.event_id));
	let (row, counts, record, queue) = (probe(), probe(), probe(), probe());
	let row_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));
	let counts_watcher =
		pin!(services.db["userroomid_notificationcount"].watch_raw_prefix_once(bob));

	let record_watcher = pin!(services.db["useridcount_notification"].watch_raw_prefix_once(bob));

	let queue_watcher = pin!(services.db["servernameevent_data"].watch_raw_prefix_once(b"$"));

	assert!(poll_once(row_watcher, &Waker::from(row.clone())).is_pending());
	assert!(poll_once(counts_watcher, &Waker::from(counts.clone())).is_pending());
	assert!(poll_once(record_watcher, &Waker::from(record.clone())).is_pending());
	assert!(poll_once(queue_watcher, &Waker::from(queue.clone())).is_pending());

	services
		.timeline
		.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock)
		.await?;

	let pdu_id = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	let count = pdu_id.pdu_count().into_unsigned();
	let probes = [("row", &row), ("counts", &counts), ("record", &record), ("queue", &queue)];

	for (name, probe) in probes {
		let seen = probe.seen.get().expect("notified");

		assert!(seen.mapped, "{name}: rode the event's write");
		assert_eq!(seen.counts, (Some(2), Some(2)), "{name}: the counts rode it too");
		assert!(seen.recorded, "{name}: and the record");
		assert!(seen.alerted, "{name}: and the alert");
		assert!(seen.badged, "{name}: and the badge");
		assert!(seen.locked, "{name}: the counters held through the commit");
		assert!(seen.unretired, "{name}: the count unretired");
		assert!(!seen.woken, "{name}: no wake before the write");
	}

	let dispatched: Vec<_> = services.sending.take_dispatched().collect();
	let email_wakes: Vec<_> = services.pusher.take_email_wakes().collect();
	let alert = (push(bob, RECIPIENT_HTTP), SendingEvent::Pdu(pdu_id));
	let badge = (push(alice, SENDER_HTTP), SendingEvent::BadgeRefresh);
	let [((user, address), frontier)] = email_wakes.as_slice() else {
		panic!("one email wake: {email_wakes:?}");
	};

	assert_eq!(dispatched.len(), 2, "one wake per row: {dispatched:?}");
	assert!(dispatched.contains(&alert), "the alert woken: {dispatched:?}");
	assert!(dispatched.contains(&badge), "and the badge: {dispatched:?}");
	assert_eq!((user.as_ref(), address.as_str()), (bob, ADDRESS), "the recipient's");
	assert!((older..count).contains(frontier), "between the notifications: {frontier}");

	Ok(())
}

/// A read committed while an append waits for its recipients' counter locks
/// stamps below the event's count, which the append takes only once it holds
/// them.
///
/// The event's notification then stays unread with a count of one, and its
/// record is there to mail. Holding the sender's counter, which sorts first,
/// parks the append after evaluation and before the recipient's lock.
#[tokio::test]
async fn a_read_while_the_append_waits_for_its_counters_stamps_below_the_event() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let (room, alice, bob) = (room_id!("!read:localhost"), alice(), bob());

	room_with(services, room, alice, &[bob]).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let older = send(services, room, alice, text("Older"), &state_lock).await?;
	let (pdu, json) = build(services, message(text("Newer"))?, alice, room, &state_lock).await?;
	let sender_counter = pusher
		.notification_increment_mutex
		.lock(&(room.to_owned(), alice.to_owned()))
		.await;

	let append =
		services
			.timeline
			.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock);

	let append = pin!(append);
	let append = settle(append).await;
	let read = pusher.reset_notification_counts_for_thread(
		bob,
		room,
		Some(&older),
		&ReceiptThread::Main,
	);

	released_after(sender_counter, read, append).await?;

	let count = services
		.timeline
		.get_pdu_count(&pdu.event_id)
		.await?
		.into_unsigned();

	let record = pusher
		.db
		.useridcount_notification
		.qry(&(bob, count))
		.await;

	assert_eq!(pusher.notification_count(bob, room).await, 1, "counted after the read");
	assert!(!pusher.notification_read(bob, &pdu, count).await, "and left unread");
	assert!(record.is_ok(), "and recorded, so it can be mailed");

	Ok(())
}

/// An append dropped while it waits for its counter locks, after evaluation,
/// leaves no event, count, record, queue row or wake.
///
/// Holding the sender's counter parks the append before its write, and
/// dropping the pending future cancels it there.
#[tokio::test]
async fn an_append_stopped_before_its_commit_leaves_no_push() -> Result {
	let Some(fixture) = fixture(mail()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let (room, alice, bob) = (room_id!("!stopped:localhost"), alice(), bob());

	room_with(services, room, alice, &[bob]).await?;
	http_pusher(services, alice, SENDER_HTTP);
	http_pusher(services, bob, RECIPIENT_HTTP);
	email_pusher(services, bob, ADDRESS);

	let state_lock = services.state.mutex.lock(room).await;
	let (pdu, json) = build(services, message(mention(bob))?, alice, room, &state_lock).await?;
	let sender_counter = pusher
		.notification_increment_mutex
		.lock(&(room.to_owned(), alice.to_owned()))
		.await;

	let append =
		services
			.timeline
			.append_pdu(&pdu, json, once(pdu.event_id.as_ref()), None, &state_lock);

	settle(pin!(append)).await;
	drop(sender_counter);

	let event = services.timeline.get_pdu_id(&pdu.event_id).await;
	let records = pusher.get_notifications(bob, None).count().await;
	let rows = queue_rows(services, b"$").await;

	assert!(event.is_err(), "the event never committed");
	assert_eq!(pusher.notification_count(bob, room).await, 0, "nor its count");
	assert_eq!(pusher.highlight_count(bob, room).await, 0, "nor its highlight");
	assert_eq!(records, 0, "nor its record");
	assert!(rows.is_empty(), "nor a queue row: {rows:?}");
	assert_eq!(pusher.take_email_wakes().count(), 0, "nor an email wake");
	assert_eq!(services.sending.take_dispatched().count(), 0, "nor a sender's wake");

	Ok(())
}

/// An event's count stays unretired through its room state's install, even
/// after an effect fails.
///
/// The event's thread relation names a root no server has, so its thread
/// effect fails after the commit; the install still runs, and the append
/// returns the thread's error.
#[tokio::test]
async fn an_events_count_stays_unretired_through_its_install() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, alice, bob) = (room_id!("!install:localhost"), alice(), bob());

	invite(services, room, alice, bob).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let content = json!({
		"m.relates_to": { "rel_type": "m.thread", "event_id": "$unknown:localhost" },
	});

	let builder = PduBuilder {
		event_type: "org.example.threaded".into(),
		state_key: Some("".into()),
		content: Raw::new(&from_value(content)?)?,
		..PduBuilder::default()
	};

	let (pdu, json) = build(services, builder, alice, room, &state_lock).await?;
	let state = services.state.prepare_local_state(&pdu).await?;
	let probe = Arc::new(AtInstall {
		services: services.clone(),
		event: pdu.event_id.clone(),
		unretired: OnceLock::new(),
	});

	let install_watcher = pin!(services.db["roomid_shortstatehash"].watch_raw_prefix_once(room));

	assert!(poll_once(install_watcher, &Waker::from(probe.clone())).is_pending());

	let appended = services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, &state_lock)
		.await;

	let installed = services
		.state_accessor
		.room_state_get_id(room, &StateEventType::from("org.example.threaded"), "")
		.await?;

	assert!(
		appended.is_err_and(|error| error.kind() == ErrorKind::InvalidParam),
		"the thread's error is returned"
	);

	assert_eq!(installed, pdu.event_id, "after the install");
	assert_eq!(probe.unretired.get(), Some(&true), "which ran before the count retired");

	Ok(())
}

/// A redaction takes its refund's counter in the event's one acquisition,
/// before its count.
///
/// Held on the recipient's counter, the redaction waits with no row written
/// and nothing woken; released, it commits, wakes its alert and the sender's
/// badge, and refunds the recipient's notification of its target.
#[tokio::test]
async fn a_redaction_waits_for_its_refunds_counter_before_its_count() -> Result {
	let Some(fixture) = fixture(everything()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let (room, alice, bob) = (room_id!("!wakes:localhost"), alice(), bob());

	room_with(services, room, alice, &[bob]).await?;
	http_pusher(services, alice, SENDER_HTTP);
	http_pusher(services, bob, RECIPIENT_HTTP);

	let state_lock = services.state.mutex.lock(room).await;
	let target = send(services, room, alice, text("Notifying"), &state_lock).await?;
	let builder = PduBuilder {
		event_type: TimelineEventType::RoomRedaction,
		content: Raw::new(&from_value(json!({ "redacts": target }))?)?,
		redacts: Some(target.clone()),
		..PduBuilder::default()
	};

	let (redaction, json) = build(services, builder, alice, room, &state_lock).await?;
	let recipient_counter = pusher
		.notification_increment_mutex
		.lock(&(room.to_owned(), bob.to_owned()))
		.await;

	services.sending.take_dispatched().for_each(drop);

	let append = services.timeline.append_pdu(
		&redaction,
		json,
		once(redaction.event_id.as_ref()),
		None,
		&state_lock,
	);

	// Pinned, so the append the settle leaves parked is the one awaited later.
	let mut append = pin!(append);

	settle(append.as_mut()).await;

	let waiting: Vec<_> = services.sending.take_dispatched().collect();
	let unwritten = services
		.timeline
		.get_pdu_id(&redaction.event_id)
		.await
		.is_err();

	drop(recipient_counter);

	let pdu_id = append.await?;
	let woken: Vec<_> = services.sending.take_dispatched().collect();
	let alert = (push(bob, RECIPIENT_HTTP), SendingEvent::Pdu(pdu_id));
	let badge = (push(alice, SENDER_HTTP), SendingEvent::BadgeRefresh);

	assert!(waiting.is_empty(), "nothing woken while it waits: {waiting:?}");
	assert!(unwritten, "nor its row written");
	assert!(woken.contains(&alert), "then its alert: {woken:?}");
	assert!(woken.contains(&badge), "and the badge: {woken:?}");
	assert_eq!(pusher.notification_count(bob, room).await, 0, "and the target refunded");

	Ok(())
}

/// A notifying redaction of a thread reply counts in the reply's thread, since
/// push evaluates the redaction before its rewrite strips the reply's relation.
///
/// The reply's own notification is refunded, so the thread counts the
/// redaction alone, the room the root alone, and only the redaction keeps a
/// record of the two.
#[tokio::test]
async fn a_redaction_of_a_thread_reply_counts_in_its_thread() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, bob) = (room_id!("!redacted:localhost"), bob());
	let (state_lock, root, reply) = notified_thread_reply(services, room).await?;
	let redaction = redact(services, plain_redaction(room, &reply), &state_lock).await?;
	let main = counter_at(services, &serialize_to_vec((bob, room))?);
	let thread = counter_at(services, &serialize_to_vec((bob, room, &root))?);
	let records: Vec<_> = services
		.pusher
		.get_notifications(bob, None)
		.map(|(count, _)| count)
		.collect()
		.await;

	let position = async |event_id| {
		services
			.timeline
			.get_pdu_id(event_id)
			.await
			.map(|pdu_id| pdu_id.pdu_count().into_unsigned())
	};

	let (redacted_at, reply_at) = (position(&redaction).await?, position(&reply).await?);

	assert_eq!((main, thread), (1, 1), "the root in the room, the redaction in its thread");
	assert!(records.contains(&redacted_at), "the redaction is recorded: {records:?}");
	assert!(!records.contains(&reply_at), "the reply's record is refunded: {records:?}");

	Ok(())
}

/// A plain redaction of a thread reply its member already read keeps its own
/// notification in the thread.
///
/// The member's unthreaded receipt cleared the reply's thread count and left no
/// thread stamp. Push counts the redaction in the reply's thread, so the refund
/// weighs that notification as one of the thread's later events, and the
/// reply, no longer counted, takes nothing off.
#[tokio::test]
async fn a_plain_redaction_of_a_read_thread_reply_keeps_its_notification() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let (room, bob) = (room_id!("!read_reply:localhost"), bob());
	let (state_lock, root, reply) = notified_thread_reply(services, room).await?;
	let thread = serialize_to_vec((bob, room, &root))?;

	services
		.pusher
		.reset_notification_counts_for_thread(bob, room, None, &ReceiptThread::Unthreaded)
		.await;

	assert_eq!(counter_at(services, &thread), 0, "the receipt cleared the reply's thread count");

	redact(services, plain_redaction(room, &reply), &state_lock).await?;

	assert_eq!(counter_at(services, &thread), 1, "the redaction's own notification kept");

	Ok(())
}

/// A self-membership event stages each kind of push apart: the sender's alert
/// and badge at one destination under distinct keys, a highlight-only alert,
/// an alert for a recipient its rules leave silent, and one for a pusher that
/// cannot be decoded, under its row's pushkey.
///
/// The highlight-only recipient's two counters are held through the write, and
/// a suppressed push at the event, queued as its write lands, survives the
/// clear of its sender's reset.
#[tokio::test]
async fn a_self_membership_push_stages_each_kind_apart() -> Result {
	let Some(fixture) = fixture(everything()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let pusher = &services.pusher;
	let room = room_id!("!kinds:localhost");
	let (alice, bob) = (alice(), bob());
	let (carol, dave) = (user_id!("@carol:localhost"), user_id!("@dave:localhost"));

	room_with(services, room, alice, &[bob, carol, dave]).await?;
	http_pusher(services, alice, SENDER_HTTP);
	http_pusher(services, bob, RECIPIENT_HTTP);
	email_pusher(services, bob, ADDRESS);
	http_pusher(services, carol, "carol-http");
	pusher
		.db
		.senderkey_pusher
		.put_raw((dave, BROKEN), b"not a pusher");

	let highlight = Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes));

	set_override_actions(services, bob, once(highlight).collect()).await?;
	set_override_actions(services, carol, Actions::new()).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let renamed = RoomMemberEventContent {
		displayname: Some("Renamed".to_owned()),
		..RoomMemberEventContent::new(MembershipState::Join)
	};

	let builder = PduBuilder::state(alice.as_str(), &renamed);
	let (pdu, json) = build(services, builder, alice, room, &state_lock).await?;
	let state = services.state.prepare_local_state(&pdu).await?;
	let suppressing = Arc::new(AtCommit {
		services: services.clone(),
		room: room.to_owned(),
		sender: alice.to_owned(),
		event: pdu.event_id.clone(),
		seen: OnceLock::new(),
	});

	let highlighted = Arc::new(AtPush::new(services, room, alice, bob, &pdu.event_id));
	let row_watcher = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));
	let counts_watcher =
		pin!(services.db["userroomid_highlightcount"].watch_raw_prefix_once(bob));

	assert!(poll_once(row_watcher, &Waker::from(suppressing.clone())).is_pending());
	assert!(poll_once(counts_watcher, &Waker::from(highlighted.clone())).is_pending());

	services
		.timeline
		.append_local_pdu(&pdu, json, once(pdu.event_id.as_ref()), state, &state_lock)
		.await?;

	let pdu_id = services
		.timeline
		.get_pdu_id(&pdu.event_id)
		.await?;

	let count = pdu_id.pdu_count().into_unsigned();
	let sender_rows = queue_rows(services, &queue_prefix(alice, SENDER_HTTP)).await;
	let alert_key = [queue_prefix(alice, SENDER_HTTP), pdu_id.as_bytes().to_vec()].concat();
	let alerted = |user: &UserId, pushkey: &str| {
		let key = [queue_prefix(user, pushkey), pdu_id.as_bytes().to_vec()].concat();

		services.db["servernameevent_data"].get_blocking(&key)
	};

	let recorded = |user: &UserId| {
		pusher
			.db
			.useridcount_notification
			.get_blocking(&serialize_to_vec((user, count)).expect("a record key"))
	};

	assert_eq!(sender_rows.len(), 2, "the sender's alert and badge: {sender_rows:?}");
	assert!(
		sender_rows.contains(&(alert_key, Vec::new())),
		"the alert under the event: {sender_rows:?}"
	);

	assert!(
		sender_rows
			.iter()
			.any(|(_, value)| value.as_slice() == [0x03]),
		"the badge under a count of its own: {sender_rows:?}"
	);

	let seen = highlighted.seen.get().expect("notified");

	assert!(seen.locked, "the highlight-only recipient's counters held through the write");
	assert_eq!(pusher.highlight_count(bob, room).await, 1, "highlighted");
	assert_eq!(pusher.notification_count(bob, room).await, 0, "without notifying");
	assert!(recorded(bob).is_ok(), "recorded");
	assert!(alerted(bob, RECIPIENT_HTTP).is_ok(), "and pushed");
	assert_eq!(pusher.take_email_wakes().count(), 0, "but not mailed");

	assert_eq!(pusher.notification_count(carol, room).await, 0, "silent rules count nothing");
	assert!(recorded(carol).is_err(), "nor record");
	assert!(alerted(carol, "carol-http").is_ok(), "yet push everything");

	assert!(alerted(dave, BROKEN).is_ok(), "a broken pusher is pushed by its row's key");
	assert!(queued(services, alice, room).contains(&pdu_id), "the event's own push stays");

	Ok(())
}

impl AtPush {
	fn new(
		services: &Arc<Services>,
		room: &RoomId,
		sender: &UserId,
		recipient: &UserId,
		event: &OwnedEventId,
	) -> Self {
		Self {
			services: services.clone(),
			room: room.to_owned(),
			sender: sender.to_owned(),
			recipient: recipient.to_owned(),
			event: event.clone(),
			seen: OnceLock::new(),
		}
	}
}

impl Wake for AtPush {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self {
			services, room, sender, recipient, event, ..
		} = &**self;

		let pusher = &services.pusher;
		let read = |map: &str, key: &[u8]| services.db[map].get_blocking(key);
		let pdu_id = read("eventid_pduid", event.as_bytes())
			.ok()
			.map(|pdu_id| RawPduId::from(&*pdu_id));

		let count = pdu_id.map(|pdu_id| pdu_id.pdu_count().into_unsigned());
		let userroom = serialize_to_vec((recipient, room)).expect("a user and room key");
		let notifications = read("userroomid_notificationcount", &userroom)
			.deserialized()
			.ok();

		let highlights = read("userroomid_highlightcount", &userroom)
			.deserialized()
			.ok();

		let recorded = count.is_some_and(|count| {
			let key = serialize_to_vec((recipient, count)).expect("a record key");

			read("useridcount_notification", &key).is_ok()
		});

		let alerted = pdu_id.is_some_and(|pdu_id| {
			let key =
				[queue_prefix(recipient, RECIPIENT_HTTP), pdu_id.as_bytes().to_vec()].concat();

			read("servernameevent_data", &key).is_ok()
		});

		let badged = count.is_some_and(|count| badge_after(services, sender, SENDER_HTTP, count));
		let counter = (room.clone(), recipient.clone());
		let locked = pusher
			.notification_increment_mutex
			.try_lock(&counter)
			.is_err()
			&& pusher
				.highlight_increment_mutex
				.try_lock(&counter)
				.is_err();

		let unretired = count.is_some_and(|count| services.globals.current_count() < count);
		let woken = pusher.take_email_wakes().count() > 0
			|| services.sending.take_dispatched().count() > 0;

		let seen = Seen {
			mapped: pdu_id.is_some(),
			counts: (notifications, highlights),
			recorded,
			alerted,
			badged,
			locked,
			unretired,
			woken,
		};

		self.seen.set(seen).ok();
	}
}

/// Whether the user's pusher has a badge row keyed by a count taken after the
/// event's.
///
/// The probe runs at the event's write, while the badge rows' counts are still
/// held, so it searches up to the highest count handed out, not the retired
/// frontier.
fn badge_after(services: &Services, user: &UserId, pushkey: &str, count: u64) -> bool {
	let prefix = queue_prefix(user, pushkey);
	let last = services.globals.pending_count().end;

	RangeInclusive::new(count.saturating_add(1), last).any(|badge| {
		let key = [prefix.as_slice(), &badge.to_be_bytes()].concat();

		services.db["servernameevent_data"]
			.get_blocking(&key)
			.is_ok()
	})
}

impl Wake for AtInstall {
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) {
		let Self { services, event, .. } = &**self;
		let unretired = services.db["eventid_pduid"]
			.get_blocking(event.as_bytes())
			.is_ok_and(|pdu_id| {
				let count = RawPduId::from(&*pdu_id)
					.pdu_count()
					.into_unsigned();

				services.globals.current_count() < count
			});

		self.unretired.set(unretired).ok();
	}
}

/// Sets up a room where bob is notified of every event, with alice's root and
/// her one thread reply to it.
///
/// Returns the room's state lock, taken once the room is set up, with the root
/// and the reply.
async fn notified_thread_reply(
	services: &Services,
	room: &RoomId,
) -> Result<(RoomMutexGuard, OwnedEventId, OwnedEventId)> {
	let (alice, bob) = (alice(), bob());

	room_with(services, room, alice, &[bob]).await?;
	set_override_actions(services, bob, once(Action::Notify).collect()).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let root = send(services, room, alice, text("Root"), &state_lock).await?;
	let threaded = json!({
		"msgtype": "m.text",
		"body": "Reply",
		"m.relates_to": { "rel_type": "m.thread", "event_id": root },
	});

	let reply = send(services, room, alice, threaded, &state_lock).await?;

	Ok((state_lock, root, reply))
}

/// Alice's redaction of `target`, naming it alone.
fn plain_redaction<'a>(room: &'a RoomId, target: &'a EventId) -> Redaction<'a> {
	Redaction {
		room,
		sender: alice(),
		target,
		content: json!({ "redacts": target }),
	}
}

/// Returns a notification counter's value.
///
/// An absent counter reads as zero.
fn counter_at(services: &Services, key: &[u8]) -> u64 {
	services.db["userroomid_notificationcount"]
		.get_blocking(key)
		.deserialized()
		.unwrap_or(0)
}

fn alice() -> &'static UserId { user_id!("@alice:localhost") }

fn bob() -> &'static UserId { user_id!("@bob:localhost") }

/// Creates a room `creator` joined, then invites and joins each member, every
/// one of them a local account.
///
/// `members` must not be empty: the first is invited as the room is created,
/// the rest after it.
async fn room_with(
	services: &Services,
	room: &RoomId,
	creator: &UserId,
	members: &[&UserId],
) -> Result {
	let (first, _) = members
		.split_first()
		.expect("at least one member");

	services
		.users
		.create(creator, Some("password"), None)
		.await?;

	invite(services, room, creator, first).await?;

	let state_lock = services.state.mutex.lock(room).await;
	let invite = RoomMemberEventContent::new(MembershipState::Invite);
	let join = RoomMemberEventContent::new(MembershipState::Join);

	for member in members.iter().skip(1) {
		let builder = PduBuilder::state(member.as_str(), &invite);

		services
			.timeline
			.build_and_append_pdu(builder, creator, room, &state_lock)
			.await?;
	}

	for member in members {
		let builder = PduBuilder::state(member.as_str(), &join);

		services
			.users
			.create(member, Some("password"), None)
			.await?;

		services
			.timeline
			.build_and_append_pdu(builder, member, room, &state_lock)
			.await?;
	}

	Ok(())
}

fn http_pusher(services: &Services, user: &UserId, pushkey: &str) {
	let data = json!({ "url": "https://gateway.test/_matrix/push/v1/notify" });

	put_pusher(services, user, "http", pushkey, &data);
}

fn email_pusher(services: &Services, user: &UserId, address: &str) {
	put_pusher(services, user, "email", address, &json!({}));
}

fn put_pusher(services: &Services, user: &UserId, kind: &str, pushkey: &str, data: &JsonValue) {
	let pusher = json!({
		"kind": kind,
		"app_id": "org.example.app",
		"pushkey": pushkey,
		"app_display_name": "Tuwunel Test",
		"device_display_name": pushkey,
		"lang": "en",
		"data": data,
	});

	services
		.pusher
		.db
		.senderkey_pusher
		.put((user, pushkey), Json(pusher));
}

fn mention(user: &UserId) -> JsonValue {
	json!({
		"msgtype": "m.text",
		"body": "Mention",
		"m.mentions": { "user_ids": [user] },
	})
}

async fn build(
	services: &Services,
	builder: PduBuilder,
	sender: &UserId,
	room: &RoomId,
	state_lock: &RoomMutexGuard,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	services
		.timeline
		.build_pdu(builder, sender, room, state_lock)
		.await
}

fn message(content: JsonValue) -> Result<PduBuilder> {
	Ok(PduBuilder {
		content: Raw::new(&from_value(content)?)?,
		..PduBuilder::default()
	})
}

fn push(user: &UserId, pushkey: &str) -> Destination {
	Destination::Push(user.to_owned(), pushkey.to_owned())
}

fn text(body: &str) -> JsonValue { json!({ "msgtype": "m.text", "body": body }) }

/// Polls a future while a guard it waits on is held, asserting it waits
/// throughout, and hands it back.
///
/// Every poll must return `Pending`; the pauses between them give reads on
/// the database pool time to finish.
async fn settle<F: Future>(mut future: Pin<&mut F>) -> Pin<&mut F> {
	for _ in 0..SETTLE_POLLS {
		assert!(
			poll_once(future.as_mut(), Waker::noop()).is_pending(),
			"must wait for the guard"
		);

		sleep(SETTLE_PAUSE).await;
	}

	future
}

async fn queue_rows(services: &Services, prefix: &[u8]) -> Vec<QueueRow> {
	services.db["servernameevent_data"]
		.raw_stream_prefix(&prefix)
		.ignore_err()
		.map(|(key, value)| (key.to_vec(), value.to_vec()))
		.collect()
		.await
}

fn queue_prefix(user: &UserId, pushkey: &str) -> Vec<u8> {
	[b"$", user.as_bytes(), &[0xFF], pushkey.as_bytes(), &[0xFF]].concat()
}

/// Gives the user's highest-priority override rule `actions`, enabling it so
/// it decides every event the user is pushed.
///
/// The predefined override has no conditions, so its actions replace every
/// other rule's.
async fn set_override_actions(services: &Services, user: &UserId, actions: Actions) -> Result {
	let event = PushRulesEvent {
		content: PushRulesEventContent {
			global: with_override_actions(Ruleset::server_default(user), actions),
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

fn with_override_actions(mut ruleset: Ruleset, actions: Actions) -> Ruleset {
	ruleset
		.set_enabled(RuleKind::Override, ".m.rule.master", true)
		.expect("a predefined rule");

	ruleset
		.set_actions(RuleKind::Override, ".m.rule.master", actions)
		.expect("a predefined rule");

	ruleset
}

fn everything() -> Figment { mail().merge(("push.everything", true)) }

fn mail() -> Figment {
	Figment::new()
		.merge(("smtp.connection_uri", "smtp://127.0.0.1:9"))
		.merge(("smtp.sender", "noreply@localhost"))
		.merge(("well_known.client", "https://localhost"))
}
