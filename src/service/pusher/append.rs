use std::{
	convert::identity,
	iter::{once, repeat_n},
	pin::pin,
	sync::Arc,
};

use futures::{
	FutureExt, Stream, StreamExt,
	future::{join, join4},
	stream::iter,
};
use ruma::{
	EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UInt, UserId,
	api::client::push::{ProfileTag, Pusher, PusherKind},
	events::{
		AnySyncTimelineEvent, TimelineEventType,
		invite_permission_config::InvitePermission,
		room::{member::MembershipState, power_levels::RoomPowerLevels},
	},
	push::{Action, Actions, HighlightTweakValue, Tweak},
	serde::Raw,
};
use serde::{Deserialize, Serialize};
use tuwunel_core::{
	Result, boxed, implement,
	smallvec::SmallVec,
	trace,
	utils::{
		BoolExt, IterStream, OptionExt, ReadyExt,
		future::{BoolExt as _, OptionFutureExt, ReadyBoolExt, TryExtExt},
		stream::{BroadbandExt, TryIgnore},
		time::now_millis,
	},
};
use tuwunel_database::{Ignore, Interfix, Json, KeyBuf, Map, Txn};
use tuwunel_matrix::{
	event::Event,
	pdu::{Count, Pdu, PduId, RawPduId},
};

use super::{
	Counters, Evaluate, RelatedEvents,
	counters::{counted_value, counter_key},
	email::{PusherKey, pusher_key},
	webpush::decode_pusher,
};
use crate::{
	rooms::{
		short::{ShortRoomId, ShortStateHash},
		state::Joins,
	},
	sending::{BadgeCounts, Destination, Wakes},
};

/// Compact metadata stored for each notified event.
///
/// The database key supplies the user and PDU count. The stored `ShortRoomId`
/// combines with that count to reconstruct the event's `PduId`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Notified {
	/// Milliseconds time at which the event notification was sent.
	pub ts: u64,

	/// ShortRoomId
	pub sroomid: ShortRoomId,

	/// The profile tag of the rule that matched this event.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tag: Option<ProfileTag>,

	/// Actions vector
	pub actions: Actions,
}

/// What evaluating an event's push rules yields, read under the room's insert
/// lock before the event takes its count or any counter lock.
///
/// Staging it needs no read but the counters', so the counter locks it names
/// are taken just before the event's count and held through its commit.
#[derive(Default)]
pub struct Push {
	verdicts: Verdicts,
	thread_root: Option<OwnedEventId>,

	/// The pushkeys owed a badge, with their owners: a local sender's, for its
	/// reset, and a local member's whom someone else removes, since that
	/// member's badge no longer counts the room.
	badges: Badges,
}

/// What an event's staged push owes once its write has committed.
///
/// The badge rows' counts, taken after the event's, are held until then.
#[must_use]
pub struct Pushed {
	alerts: Wakes,
	badges: Wakes,
	mails: Vec<PusherKey>,
	_counts: BadgeCounts,
}

/// The event an evaluated push is staged for, at its position.
///
/// The notification records are staged at the count `pdu_id` carries, so it
/// must be this event's position.
#[derive(Clone, Copy)]
pub struct Placed<'a> {
	/// The event being appended.
	pub pdu: &'a Pdu,

	/// Its position, at the count the append took.
	pub pdu_id: RawPduId,
}

/// Every recipient's verdict on one event: whom it counts for, and which
/// pushers it reaches.
#[derive(Default)]
struct Verdicts {
	recipients: Vec<Recipient>,
	queued: Vec<Destination>,
	mails: Vec<PusherKey>,
}

struct Verdict {
	recipient: Option<Recipient>,
	reach: Reach,
}

/// A recipient the event notifies or highlights, and the actions recorded for
/// it.
struct Recipient {
	user: OwnedUserId,
	notify: bool,
	highlight: bool,
	actions: Actions,
}

/// The pushers of one recipient an event reaches: those queued a push, and
/// the email pushers it wakes, usually none.
#[derive(Default)]
struct Reach {
	queued: Queued,
	mails: Vec<PusherKey>,
}

enum Target {
	/// A queued push: an HTTP pusher, or one that cannot be decoded.
	Queue(Destination),

	/// A wake for an email pusher, which mails the recorded notification.
	Mail(PusherKey),
}

/// The values of one evaluated event shared by every recipient of it.
///
/// Each is resolved once per event and read once per recipient, so grouping
/// them keeps the per-recipient call from growing an argument per lookup.
#[derive(Clone, Copy)]
struct Context<'a> {
	pdu: &'a Pdu,
	power_levels: Option<&'a RoomPowerLevels>,
	serialized: &'a Raw<AnySyncTimelineEvent>,
	related_events: Option<&'a Arc<RelatedEvents>>,
	room_joined_count: UInt,
}

/// Where an event's counts land: its room, or the thread it replies in.
#[derive(Clone, Copy)]
struct Counted<'a> {
	room_id: &'a RoomId,
	thread_root: Option<&'a EventId>,
}

type Increment<'a> = (&'a Arc<Map>, KeyBuf);

/// A recipient's queued pushes; usually one.
type Queued = SmallVec<[Destination; 1]>;

/// Pushkeys owed a badge, each with its owner; usually one.
type Badges = SmallVec<[(OwnedUserId, String); 1]>;

/// The membership a member event's content names, the rest left undecoded.
#[derive(Deserialize)]
struct Membership {
	membership: MembershipState,
}

/// Evaluates every recipient's push rules against an event about to be
/// appended.
///
/// Evaluation only reads, before the append locks any counter or takes the
/// event's count: the recipients, power levels, rules and pushers as they
/// stand before the event's write. A federated event's write also stages the
/// memberships its room's next state adds. Before that replay is staged,
/// evaluation applies its joined-member changes, `joins`, to both the
/// recipients and the room's joined count. Power levels are read from
/// `state`, else from the room's current state. Evaluation also returns the
/// pushkeys owed a badge: a local sender is owed one for its reset, and so is
/// each local user other than the sender in `departed`, the users the prepared
/// transitions make leave or ban. An event placed already redacted notifies no
/// one, as the redaction of a placed event takes back what it raised.
#[implement(super::Service)]
// size firewall
#[boxed(debug)]
#[tracing::instrument(name = "evaluate", level = "debug", skip_all)]
pub(crate) async fn evaluate<'a>(
	&'a self,
	pdu: &'a Pdu,
	departed: impl Iterator<Item = &'a UserId> + Send + 'a,
	joins: Option<&'a Joins<'_>>,
	state: Option<ShortStateHash>,
) -> Push {
	let (room_id, sender) = (pdu.room_id(), pdu.sender());

	// Only local users can own pushers; a sender's own departure owes no more.
	let badges = once(sender)
		.chain(departed.filter(|user| *user != sender))
		.filter(|user| self.services.globals.user_is_local(user))
		.stream()
		.flat_map(|user| {
			self.get_pushkeys(user)
				.map(move |pushkey| (user.to_owned(), pushkey.to_owned()))
		})
		.collect::<Badges>();

	if pdu.is_redacted() {
		// Send generality
		let badges = badges.boxed().await;

		return Push { badges, ..Default::default() };
	}

	let target = self.membership_target(pdu);

	// Send generality
	let (target, badges) = join(target, badges).boxed().await;

	// Each changed user gets one membership decision, taken from the prepared
	// state; the target is evaluated last.
	let recipients = self
		.local_members(room_id, joins)
		.ready_filter(|user| *user != sender && target != Some(*user))
		.map(ToOwned::to_owned)
		.broad_filter_map(async |user| {
			let users = &self.services.users;
			let active = users.is_active(&user);
			let ignored = users.user_is_ignored(sender, &user);

			active
				.and(ignored.is_false())
				.await
				.then_some(user)
		})
		.chain(iter(target.map(ToOwned::to_owned)));

	let recipients = pin!(recipients);
	let (first, rest) = recipients.into_future().await;
	let Some(first) = first else {
		return Push { badges, ..Default::default() };
	};

	let power_levels = self.power_levels(room_id, state).ok();

	let serialized = pdu.to_push_format();
	let room_joined_count = self
		.joined_count(room_id)
		.map(|count| joins.map_or(count, |joins| joins.count(count)));

	let (thread_root, related_events, room_joined_count, power_levels) = join4(
		self.services.threads.get_thread_id(pdu),
		self.related_events(pdu),
		room_joined_count,
		power_levels,
	)
	.await;

	let context = Context {
		pdu,
		power_levels: power_levels.as_ref(),
		serialized: &serialized,
		related_events: related_events.as_ref(),
		room_joined_count,
	};

	let verdicts = iter([first])
		.chain(rest)
		.broad_then(|user| self.evaluate_for_user(user, context))
		.ready_fold(Verdicts::default(), Verdicts::merge)
		.await;

	Push { verdicts, thread_root, badges }
}

/// Returns the user an `m.room.member` event names, when it may notify them.
///
/// The named user is evaluated as a recipient even when not joined, so an
/// invite can notify its invitee. It must be an active local user, and an
/// invite it withholds under MSC4155 does not notify.
#[implement(super::Service)]
async fn membership_target<'a>(&self, pdu: &'a Pdu) -> Option<&'a UserId> {
	let target = pdu
		.kind()
		.eq(&TimelineEventType::RoomMember)
		.then(|| pdu.state_key())
		.flatten()
		.map(<&UserId>::try_from)?
		.ok()?;

	let notifiable = self.services.users.is_active_local(target).await
		&& self.invite_notifiable(pdu, target).await;

	notifiable.then_some(target)
}

/// MSC4155: whether an invite may notify the user it names.
///
/// Every other membership transition notifies as before; only an invite the
/// recipient ignores or blocks is withheld, matching what sync serves them.
#[implement(super::Service)]
async fn invite_notifiable(&self, pdu: &Pdu, user_id: &UserId) -> bool {
	let is_invite = pdu
		.get_content()
		.is_ok_and(|content: Membership| content.membership == MembershipState::Invite);

	!is_invite
		|| self
			.services
			.users
			.invite_permission(pdu.sender(), user_id)
			.await
			.eq(&InvitePermission::Allow)
}

/// Streams the room's local joined members with a replay's joined-member
/// changes, `joins`, applied.
///
/// A user the replay changes is decided by `joins` alone, and one it joins
/// follows the members as indexed. Guests and deactivated users stay in.
#[implement(super::Service)]
pub(super) fn local_members<'a>(
	&'a self,
	room_id: &'a RoomId,
	joins: Option<&'a Joins<'_>>,
) -> impl Stream<Item = &'a UserId> + Send + 'a {
	let joined = joins
		.into_iter()
		.flat_map(Joins::joined)
		.filter(move |user| self.services.globals.user_is_local(user))
		.stream();

	self.services
		.state_cache
		.local_users_in_room(room_id)
		.ready_filter(move |user| joins.is_none_or(|joins| !joins.changes(user)))
		.chain(joined)
}

#[implement(super::Service)]
async fn power_levels(
	&self,
	room_id: &RoomId,
	state: Option<ShortStateHash>,
) -> Result<RoomPowerLevels> {
	let state = self
		.services
		.state
		.snapshot_or_current(room_id, state)
		.await?;

	self.services
		.state_accessor
		.get_power_levels_at(state)
		.await
}

/// Evaluates one recipient's rules against the event.
///
/// An event that notifies or highlights the recipient counts for it and is
/// recorded. Under `push.everything`, one that does neither still queues a push
/// to the recipient's HTTP and undecodable pushers, with no count or record
/// and no email wake.
#[implement(super::Service)]
async fn evaluate_for_user(
	&self,
	user: OwnedUserId,
	Context {
		pdu,
		power_levels,
		serialized,
		related_events,
		room_joined_count,
	}: Context<'_>,
) -> Verdict {
	// No rule matches an event for its own sender, so their rules go unread.
	let own = user == pdu.sender();
	let ruleset = own
		.is_false()
		.then_async(|| self.ruleset(&user))
		.await;

	let actions = ruleset
		.as_ref()
		.map_async(|ruleset| {
			self.get_actions(Evaluate {
				user: &user,
				ruleset,
				power_levels,
				pdu: serialized,
				room_id: pdu.room_id(),
				related_events,
				room_joined_count,
			})
		})
		.unwrap_or_default()
		.await;

	let notify = actions.iter().any(Action::should_notify);

	let highlight = actions.iter().any(|action| {
		matches!(action, Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)))
	});

	trace!(
		%user,
		event_id = %pdu.event_id(),
		actions = %actions.len(),
		notify,
		highlight,
		"Push rules evaluated",
	);

	let counted = notify || highlight;
	let pushed = counted || self.services.config.push.everything;
	let mailable = notify && self.services.sendmail.is_enabled();
	let reach = pushed
		.then_async(|| self.reach(&user, mailable))
		.unwrap_or_default()
		.await;

	let recipient = counted.then(|| Recipient {
		user,
		notify,
		highlight,
		actions: actions.into(),
	});

	Verdict { recipient, reach }
}

/// Classifies the pushers of a user an event reaches.
///
/// HTTP and Web Push pushers are queued a push; Web Push delivery checks the
/// activation. Email is built from the recorded rows, so only a notification
/// wakes an email pusher, and none is woken while mail is off. A pusher that
/// cannot be decoded is queued a push under its row's pushkey, and its delivery
/// reports the fault.
#[implement(super::Service)]
async fn reach(&self, user: &UserId, mailable: bool) -> Reach {
	let target = |(pushkey, pusher): (&str, Option<Pusher>)| match pusher
		.map(|Pusher { ids, kind, .. }| (kind, ids.pushkey))
	{
		| None => Some(Target::Queue(Destination::Push(user.to_owned(), pushkey.to_owned()))),
		| Some((PusherKind::Email(_), _)) if mailable =>
			Some(Target::Mail(pusher_key(user, pushkey))),
		| Some((
			PusherKind::Http(_) | PusherKind::WebPush(_) | PusherKind::UnstableWebPush(_),
			pushkey,
		)) => Some(Target::Queue(Destination::Push(user.to_owned(), pushkey))),
		| Some(_) => None,
	};

	self.keyed_pushers(user)
		.ready_filter_map(target)
		.ready_fold(Reach::default(), Reach::with)
		.await
}

/// The user's pushers by pushkey, each `None` when it cannot be decoded.
///
/// The pushkey comes from the row's key, so a pusher that cannot be decoded is
/// still known by it.
#[implement(super::Service)]
fn keyed_pushers<'a>(
	&'a self,
	user: &'a UserId,
) -> impl Stream<Item = (&'a str, Option<Pusher>)> + Send + 'a {
	let prefix = (user, Interfix);

	self.db
		.senderkey_pusher
		.stream_prefix(&prefix)
		.ignore_err()
		.map(|((_, pushkey), pusher): ((Ignore, &str), &[u8])| {
			(pushkey, decode_pusher(pusher).ok())
		})
}

/// Yields the pairs whose notification counter the event's write locks: every
/// recipient it records a notification for.
///
/// A highlight-only notification is recorded too, and its read flag is the
/// notification class's stamp, so its pair is locked on that class as well.
#[implement(Push)]
pub(crate) fn notified<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Iterator<Item = (OwnedRoomId, OwnedUserId)> + Send + 'a {
	self.verdicts
		.recipients
		.iter()
		.map(move |recipient| (room_id.to_owned(), recipient.user.clone()))
}

/// Returns the thread push counted the event in, if any.
///
/// A redaction counted in its target's thread is one of that thread's later
/// events for the refund.
#[implement(Push)]
#[inline]
pub(crate) fn thread_root(&self) -> Option<&EventId> { self.thread_root.as_deref() }

/// Yields the pairs whose highlight counter the event's write locks: every
/// recipient it highlights.
///
/// A reset takes only the notification lock.
#[implement(Push)]
pub(crate) fn highlighted<'a>(
	&'a self,
	room_id: &'a RoomId,
) -> impl Iterator<Item = (OwnedRoomId, OwnedUserId)> + Send + 'a {
	self.verdicts
		.recipients
		.iter()
		.filter(|recipient| recipient.highlight)
		.map(move |recipient| (room_id.to_owned(), recipient.user.clone()))
}

/// Stages an evaluated event's push in its write, under the counter locks
/// [`Push::notified`] and [`Push::highlighted`] name: each recipient's counts
/// and notification record, a queue row per queued destination, and the badge
/// rows of a local sender and of a local member the event removes.
///
/// A count is read through the write, so a pair the write already reset
/// counts from zero. The caller holds what is returned through the commit,
/// then sends its wakes, the email pushers' among them.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn stage_push(
	&self,
	txn: Txn,
	counters: &Counters,
	Push { verdicts, thread_root, badges }: Push,
	placed: Placed<'_>,
) -> (Txn, Pushed) {
	let Verdicts { recipients, queued, mails } = verdicts;
	let Placed { pdu, pdu_id } = placed;
	let counted = Counted {
		room_id: pdu.room_id(),
		thread_root: thread_root.as_deref(),
	};

	let txn = self
		.stage_counts(txn, counters, &recipients, counted)
		.await;

	let txn = self.stage_records(txn, recipients, pdu_id);
	let (txn, alerts, (badges, counts)) = self.stage_queues(txn, queued, placed, badges);

	(txn, Pushed { alerts, badges, mails, _counts: counts })
}

/// Stages each recipient's notification and highlight increments, main or
/// thread, each read through the write under its counter lock.
///
/// Every read is built before the first await, since a closure holding the
/// write across an await would not be `Send`. The counts are collected before
/// the first put, which ends the reads' borrow of the write.
#[implement(super::Service)]
async fn stage_counts(
	&self,
	txn: Txn,
	counters: &Counters,
	recipients: &[Recipient],
	counted: Counted<'_>,
) -> Txn {
	if recipients.is_empty() {
		return txn;
	}

	let reads: Vec<_> = recipients
		.iter()
		.flat_map(|recipient| self.increments(counters, recipient, counted))
		.map(|(counter, key)| {
			txn.get(counter, &key)
				.map(counted_value)
				.map(move |count| (counter, key, count))
		})
		.collect();

	let counts: Vec<_> = reads
		.into_iter()
		.stream()
		.broad_then(identity)
		.collect()
		.await;

	counts
		.into_iter()
		.fold(txn, |mut txn, (counter, key, count)| {
			txn.raw_put(counter, key, count.saturating_add(1));
			txn
		})
}

/// Yields the counters an event increments for one recipient, under the key
/// of its room or of the event's thread.
///
/// Both counters take the same key, so it is encoded once and copied only for
/// a recipient that increments both.
#[implement(super::Service)]
fn increments<'a>(
	&'a self,
	counters: &Counters,
	recipient: &Recipient,
	Counted { room_id, thread_root }: Counted<'_>,
) -> impl Iterator<Item = Increment<'a>> + use<'a> {
	let Recipient { user, notify, highlight, .. } = recipient;
	let notification = notify.then_some(&self.db.userroomid_notificationcount);
	let highlights = highlight.then_some(&self.db.userroomid_highlightcount);
	let key = counter_key(user, room_id, thread_root);
	let copies = usize::from(*notify).saturating_add(usize::from(*highlight));

	debug_assert!(!notify || counters.covers(room_id, user), "{user} unlocked");
	debug_assert!(
		!highlight || counters.covers_highlight(room_id, user),
		"{user}'s highlights unlocked"
	);

	notification
		.into_iter()
		.chain(highlights)
		.zip(repeat_n(key, copies))
}

/// Stages each recipient's notification record at the event's position.
///
/// The record is stamped here, under the counter locks just before the
/// commit, so its time follows the counts as it did when each recipient
/// committed alone.
#[implement(super::Service)]
fn stage_records(&self, txn: Txn, recipients: Vec<Recipient>, pdu_id: RawPduId) -> Txn {
	let PduId { shortroomid, count } = pdu_id.into();

	debug_assert!(matches!(count, Count::Normal(_)), "an appended event's count is normal");

	let (ts, count) = (now_millis(), count.into_unsigned());

	recipients
		.into_iter()
		.fold(txn, |mut txn, Recipient { user, actions, .. }| {
			let record = Notified {
				ts,
				sroomid: shortroomid,
				tag: None,
				actions,
			};

			txn.put(&self.db.useridcount_notification, (&user, count), Json(&record));
			txn
		})
}

/// Stages a queue row per queued destination, and a badge row per pushkey owed
/// one.
///
/// The caller holds the returned badge counts until the write has committed,
/// so no badge row's count retires before the row exists.
#[implement(super::Service)]
fn stage_queues<Dests, Owed>(
	&self,
	mut txn: Txn,
	queued: Dests,
	Placed { pdu_id, .. }: Placed<'_>,
	badges: Owed,
) -> (Txn, Wakes, (Wakes, BadgeCounts))
where
	Dests: IntoIterator<Item = Destination>,
	Owed: IntoIterator<Item = (OwnedUserId, String)>,
{
	let sending = &self.services.sending;
	let alerts = sending.stage_pdu(&mut txn, queued, &pdu_id);
	let badges = sending.stage_badges(&mut txn, badges);

	(txn, alerts, badges)
}

/// Sends what an event's staged push owes once its write has committed: every
/// email wake, then the alerts' wakes and the badges'.
///
/// The caller still holds the event's count, so each email wake samples a
/// frontier below the event's notification, and a pusher whose cursor starts
/// from that frontier includes the event in its first scan. No wake precedes
/// its row, so none is lost to a sender finding the row absent.
#[implement(super::Service)]
pub(crate) fn wake(&self, Pushed { alerts, badges, mails, _counts }: Pushed) {
	for mail in mails {
		self.wake_email(mail);
	}

	self.services.sending.wake(alerts);
	self.services.sending.wake(badges);
}

#[implement(Verdicts)]
fn merge(
	mut self,
	Verdict {
		recipient,
		reach: Reach { queued, mails },
	}: Verdict,
) -> Self {
	self.recipients.extend(recipient);
	self.queued.extend(queued);
	self.mails.extend(mails);
	self
}

#[implement(Reach)]
fn with(mut self, target: Target) -> Self {
	match target {
		| Target::Queue(dest) => self.queued.push(dest),
		| Target::Mail(pusher) => self.mails.push(pusher),
	}

	self
}
