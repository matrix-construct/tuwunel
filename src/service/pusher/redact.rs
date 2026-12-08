//! Takes a redacted event back out of the unread counts it raised.
//!
//! The counters only ever grow on append and drop to zero on a receipt, so a
//! redacted event would otherwise stay counted until the user reads past it.

use std::sync::Arc;

use futures::{
	FutureExt, StreamExt, TryStreamExt,
	future::{OptionFuture, join, join4},
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
	api::Direction, events::relation::RelationType, push::Action,
};
use tuwunel_core::{
	Result, debug_warn, implement,
	utils::{BoolExt, FutureBoolExt, IterStream, OptionExt, stream::BroadbandExt},
};
use tuwunel_database::{Deserialized, Handle, Map, Txn};
use tuwunel_matrix::{
	event::{Event, RelationTypeEqual},
	pdu::{Count, Pdu, PduId, RawPduId},
};

use super::{
	Counters, Notified,
	counters::{counted_value, counter_key},
};
use crate::rooms::{short::ShortRoomId, state::Joins};

/// Tells whether an action raises a counter.
///
/// `Action::should_notify` raises the notification counter and
/// `Action::is_highlight` the highlight counter, as on append.
type Raises = fn(&Action) -> bool;

/// One of the user's two counters.
///
/// The notification and highlight counters differ only in these fields.
#[derive(Clone, Copy)]
struct Counter<'a> {
	counts: &'a Arc<Map>,
	raises: Raises,
}

/// A redacted event's refund, read before the redaction takes its counter
/// locks.
///
/// It holds each local member with a notification record for the event, the
/// counters its actions raised and what the thread's later replies settle for
/// each, the members read as any replay staged with the redaction leaves them.
/// Staging reads the counters, the receipt stamps and the redaction's own
/// record through the write, and walks nothing. A receipt removing the thread
/// stamp after preparation leaves the counter unchanged, keeping any increment
/// of the redaction itself, and a main-timeline receipt moving the room stamp
/// past an unwalked thread event leaves its thread counter one high until a
/// thread or unthreaded receipt.
pub(crate) struct Refund {
	room_id: OwnedRoomId,
	shortroomid: ShortRoomId,
	count: u64,
	thread_root: Option<OwnedEventId>,
	root: Option<Count>,
	candidates: Vec<Candidate>,
}

/// A member holding a notification record for the redacted event.
///
/// Staging deletes the record even when neither counter falls.
struct Candidate {
	user: OwnedUserId,

	/// What settles the notification counter, when the event raised it.
	notifications: Option<Replies>,

	/// What settles the highlight counter, when the event raised it.
	highlights: Option<Replies>,
}

/// What a thread event's later replies settle for one of its counters.
///
/// Read before the lock, so staging decides a counter without walking the
/// thread under it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Replies {
	/// Not walked: the event is in no thread, the user had read its thread, or
	/// the user's room stamp had not reached the event.
	Unwalked,

	/// The walk ended within its budget and bound, this many replies having
	/// raised the counter.
	Raised(usize),

	/// The walk reached its budget or its bound, so the counter keeps the event.
	Undecided,
}

/// Where a redacted event was counted.
///
/// The same for every member, so each member's reads take it by copy.
#[derive(Clone, Copy)]
struct Redacted<'a> {
	room_id: &'a RoomId,
	shortroomid: ShortRoomId,
	count: u64,
	thread_root: Option<&'a EventId>,

	/// The thread root's position, when it is a normal one.
	root: Option<Count>,
}

/// What staging shares across a refund's candidates.
///
/// The guards prove each candidate's locks, and the redaction's own reply is
/// located once, so each candidate's record of it is read through the write.
#[derive(Clone, Copy)]
struct Scope<'a> {
	counters: &'a Counters,
	redacted: Redacted<'a>,

	/// The redaction's position, when push counted it in the redacted event's
	/// thread.
	redaction_count: Option<u64>,
}

/// One member's counters and receipt stamps under the locks, read through the
/// redaction's write.
///
/// A counter is `None` when the event did not raise it or its row is absent.
/// In either case staging leaves it untouched.
struct RefundInputs {
	notifications: Option<u64>,
	highlights: Option<u64>,
	thread_read: Option<u64>,
	room_read: Option<u64>,

	/// The actions of the redaction's own notification, when push counted it
	/// in the thread for the member.
	own: Option<Notified>,
}

/// The lowered value of each counter a candidate's refund writes.
///
/// `None` skips the write: an unraised or cleared counter, one no longer
/// counting the event, or one the reply walk could not settle.
struct Lowered {
	notifications: Option<u64>,
	highlights: Option<u64>,
}

/// Reads a redacted event's refund before the redaction takes its counter
/// locks.
///
/// Each local member's notification record for the event goes, and the counts
/// it raised drop by one while they still count it. Only an append and a
/// redaction of the event write the records, under the event's guard, and the
/// later replies change only under the room's insert lock, so what this reads
/// stands through the redaction's write.
///
/// Runs before `timeline` strips the relations the thread lookup reads. A
/// federated redaction's replay has yet to stage its membership changes, so
/// the members are read with them, `joins`, applied, as push reads them. An
/// event no member holds a record for has no refund.
#[implement(super::Service)]
#[tracing::instrument(name = "refund", level = "debug", skip_all)]
pub(crate) async fn prepare_refund(
	&self,
	pdu_id: &RawPduId,
	event_id: &EventId,
	pdu: CanonicalJsonObject,
	joins: Option<&Joins<'_>>,
) -> Option<Refund> {
	let PduId { shortroomid, count: Count::Normal(count) } = (*pdu_id).into() else {
		return None;
	};

	let pdu = Pdu::from_object_and_eventid(event_id, pdu)
		.inspect_err(|error| debug_warn!(%event_id, %error, "Redacted event kept its counts"))
		.ok()?;

	let thread_root = self.services.threads.get_thread_id(&pdu).await;
	let root = self
		.thread_root_count(thread_root.as_deref())
		.await;

	let room_id = pdu.room_id();
	let redacted = Redacted {
		room_id,
		shortroomid,
		count,
		thread_root: thread_root.as_deref(),
		root,
	};

	let candidates: Vec<_> = self
		.local_members(room_id, joins)
		.map(ToOwned::to_owned)
		.broad_filter_map(|user| self.candidate(user, redacted))
		.collect()
		.await;

	candidates.is_empty().is_false().then(|| Refund {
		room_id: pdu.room_id,
		shortroomid,
		count,
		thread_root,
		root,
		candidates,
	})
}

/// Returns the thread root's position when it is a normal one.
///
/// An unknown, unreadable or backfilled root has none, which leaves a walk of
/// its replies undecided.
#[implement(super::Service)]
async fn thread_root_count(&self, thread_root: Option<&EventId>) -> Option<Count> {
	thread_root
		.map_async(|root| self.services.timeline.get_pdu_count(root))
		.map(|root| {
			root.and_then(Result::ok)
				.filter(|root| matches!(root, Count::Normal(_)))
		})
		.await
}

/// Reads one member's notification record for the redacted event, and what
/// settles each counter its actions raised.
///
/// A member whose record is unreadable is left out, keeping its counts.
#[implement(super::Service)]
async fn candidate(&self, user: OwnedUserId, redacted: Redacted<'_>) -> Option<Candidate> {
	let notified: Notified = self
		.db
		.useridcount_notification
		.qry(&(&user, redacted.count))
		.await
		.deserialized()
		.ok()?;

	let walk = self.walks_replies(&user, redacted).await;
	let raises = |counter: Counter<'_>| notified.actions.iter().any(counter.raises);
	let (notifications, highlights) = (self.notifications(), self.highlights());
	let (notifications, highlights) = join(
		raises(notifications)
			.then_async(|| self.later_replies(notifications, &user, redacted, walk)),
		raises(highlights).then_async(|| self.later_replies(highlights, &user, redacted, walk)),
	)
	.await;

	Some(Candidate { user, notifications, highlights })
}

/// Checks whether only the thread's later replies can settle the member's
/// counters for the redacted event.
///
/// Under the lock a thread stamp settles both counters, and so does a room
/// stamp still behind the event, since no receipt has cleared the event's count.
/// So preparation walks only for a member holding no thread stamp whose room
/// stamp is at or past the event, or fails to read for another reason than
/// absence, and skips both reads for an unknown or backfilled root, because the
/// walk is already undecided.
#[implement(super::Service)]
async fn walks_replies(&self, user: &UserId, redacted: Redacted<'_>) -> bool {
	let Redacted {
		room_id,
		count,
		thread_root: Some(root),
		root: Some(_),
		..
	} = redacted
	else {
		return false;
	};

	// A stamp that fails to read for another reason than absence may read under
	// the lock, so it is walked.
	let read_in_room = self
		.last_notification_read(user, room_id)
		.map(|read| read.map_or_else(|error| !error.is_not_found(), |read| read >= count));

	let no_thread_stamp = self
		.last_thread_notification_read(user, room_id, root)
		.map(|read| read.is_err());

	// Most members have not read past a recent event, so the room stamp leads.
	read_in_room.and(no_thread_stamp).await
}

#[implement(super::Service)]
fn notifications(&self) -> Counter<'_> {
	Counter {
		counts: &self.db.userroomid_notificationcount,
		raises: Action::should_notify,
	}
}

#[implement(super::Service)]
fn highlights(&self) -> Counter<'_> {
	Counter {
		counts: &self.db.userroomid_highlightcount,
		raises: Action::is_highlight,
	}
}

/// Reads what the thread's later replies settle for a counter the event
/// raised, before the lock.
///
/// A thread event is walked, for a member `walks_replies` picks, to one past
/// the counter's value: under the insert lock a counter only falls, by a reset,
/// or rises by the redaction's own increment, so the value its lock guards
/// cannot pass that bound. An unknown or backfilled root leaves it undecided
/// without reading the counter.
#[implement(super::Service)]
async fn later_replies(
	&self,
	counter: Counter<'_>,
	user: &UserId,
	redacted: Redacted<'_>,
	walk: bool,
) -> Replies {
	let Redacted { room_id, thread_root: Some(root), .. } = redacted else {
		return Replies::Unwalked;
	};

	if redacted.root.is_none() {
		return Replies::Undecided;
	}

	if !walk {
		return Replies::Unwalked;
	}

	let value: u64 = counter
		.counts
		.qry(&(user, room_id, root))
		.await
		.deserialized()
		.unwrap_or(0);

	self.walk_replies(counter, user, redacted, value.saturating_add(1))
		.await
}

/// Walks the thread's later replies until `bound` of them raised the counter.
///
/// A counter holds the thread's latest notifying events, so the redacted reply
/// is among them exactly while fewer later replies than its value raised it
/// for the user. Reading `thread_latest_reply_search_limit` relation rows,
/// reaching `bound`, a failed row read, or an unknown or backfilled root
/// leaves it undecided. The redaction's own row is not yet committed, and its
/// caller weighs it. Only direct thread replies are seen, while the thread
/// bucket takes any event within three relation hops of the root, so a
/// notifying event that joins it by such a hop can leave the count one low.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn walk_replies(
	&self,
	counter: Counter<'_>,
	user: &UserId,
	redacted: Redacted<'_>,
	bound: u64,
) -> Replies {
	let Redacted { shortroomid, count, root: Some(root), .. } = redacted else {
		return Replies::Undecided;
	};

	let limit = usize::try_from(bound).unwrap_or(usize::MAX);
	let budget = self
		.services
		.server
		.config
		.rooms
		.redaction
		.thread_latest_reply_search_limit;

	// Reaching the budget or the bound ends it in Err, keeping the count.
	self.services
		.pdu_metadata
		.relation_counts(root, Some(Count::Normal(count)), Direction::Forward, budget)
		.inspect_err(|error| debug_warn!(%error, "Relation read failed, count kept"))
		.map_err(drop)
		.try_fold((0_usize, 0_usize), async |(seen, raised), reply| {
			let seen = seen.saturating_add(1);

			// Reaching the budget leaves the refund undecided, so this row needs no
			// notification lookup.
			if seen >= budget {
				return Err(());
			}

			let reply_raised = self
				.raised_by_reply(counter, user, shortroomid, reply)
				.await;

			let raised = raised.saturating_add(usize::from(reply_raised));

			raised
				.lt(&limit)
				.then_some((seen, raised))
				.ok_or(())
		})
		.map(|walk| walk.map_or(Replies::Undecided, |(_, raised)| Replies::Raised(raised)))
		.await
}

/// Whether a reply raised the counter for the user as a direct thread reply.
///
/// The user's notification record decides first, so a reply that never
/// notified them costs no event load.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn raised_by_reply(
	&self,
	counter: Counter<'_>,
	user: &UserId,
	shortroomid: ShortRoomId,
	count: Count,
) -> bool {
	let raised = self
		.db
		.useridcount_notification
		.qry(&(user, count.into_unsigned()))
		.await
		.deserialized()
		.is_ok_and(|notified: Notified| notified.actions.iter().any(counter.raises));

	let pdu_id: RawPduId = PduId { shortroomid, count }.into();

	raised
		&& self
			.services
			.timeline
			.get_pdu_from_id(&pdu_id)
			.await
			.is_ok_and(|reply| RelationType::Thread.relation_type_equal(&reply))
}

/// Returns the notification counter pair of every candidate.
///
/// A refund removes every candidate's record, and a receipt resets both
/// counters and moves their stamps under the notification lock, so even a
/// highlight-only refund needs that lock. The caller locks these pairs before
/// taking the event's count.
#[implement(Refund)]
#[inline]
pub(crate) fn notified(&self) -> impl Iterator<Item = (OwnedRoomId, OwnedUserId)> + Send + '_ {
	self.candidates
		.iter()
		.map(|candidate| self.pair(candidate))
}

/// Returns the highlight counter pair of each candidate whose highlight
/// counter the event raised.
///
/// The caller locks these pairs before taking the event's count.
#[implement(Refund)]
#[inline]
pub(crate) fn highlighted(&self) -> impl Iterator<Item = (OwnedRoomId, OwnedUserId)> + Send + '_ {
	self.candidates
		.iter()
		.filter(|candidate| candidate.highlights.is_some())
		.map(|candidate| self.pair(candidate))
}

#[implement(Refund)]
fn pair(&self, candidate: &Candidate) -> (OwnedRoomId, OwnedUserId) {
	(self.room_id.clone(), candidate.user.clone())
}

/// Stages a prepared refund in the redaction's write, under the counter locks
/// [`Refund::notified`] and [`Refund::highlighted`] name.
///
/// Each member's record for the event goes, so a second redaction of it
/// refunds nothing. Each counter the event raised is read through the write,
/// with the receipt stamps its verdict rests on, so a reset or an increment
/// the same write staged counts, and drops by one while it still counts the
/// event. `redaction_position` is the redaction's position when push counted
/// it in the event's thread, where its own notification is one of the
/// thread's later events.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn stage_refund(
	&self,
	txn: Txn,
	counters: &Counters,
	refund: &Refund,
	redaction_position: Option<RawPduId>,
) -> Txn {
	let redaction_count = redaction_position.map(|pdu_id| pdu_id.pdu_count().into_unsigned());

	let scope = Scope {
		counters,
		redacted: refund.redacted(),
		redaction_count,
	};

	self.stage_candidates(txn, scope, refund).await
}

/// Reports whether the redacted event was counted in `thread`.
///
/// A redaction push counted in the same thread is one of its later events, as
/// a thread reply or a plain redaction of one is.
#[implement(Refund)]
#[inline]
pub(crate) fn counted_in(&self, thread: Option<&EventId>) -> bool {
	thread.is_some() && self.thread_root.as_deref() == thread
}

#[implement(Refund)]
fn redacted(&self) -> Redacted<'_> {
	Redacted {
		room_id: &self.room_id,
		shortroomid: self.shortroomid,
		count: self.count,
		thread_root: self.thread_root.as_deref(),
		root: self.root,
	}
}

/// Stages the refund for each candidate.
///
/// Every read is built before the first await, since a closure holding the
/// write across an await would not be `Send`, and the verdicts are collected
/// before the first staged write, which ends the reads' borrow of it.
#[implement(super::Service)]
async fn stage_candidates(&self, txn: Txn, scope: Scope<'_>, refund: &Refund) -> Txn {
	let reads: Vec<_> = refund
		.candidates
		.iter()
		.map(|candidate| {
			self.refund_inputs(&txn, scope, candidate)
				.map(move |inputs| (candidate, inputs))
		})
		.collect();

	let lowered: Vec<_> = reads
		.into_iter()
		.stream()
		.broad_then(async |read| {
			let (candidate, inputs) = read.await;
			let lowered = self.lowered(candidate, &inputs, scope.redacted);

			(candidate, lowered)
		})
		.collect()
		.await;

	lowered
		.into_iter()
		.fold(txn, |txn, (candidate, lowered)| {
			self.stage_lowered(txn, &candidate.user, scope.redacted, lowered)
		})
}

/// Builds the reads of one candidate's counters and stamps under the locks,
/// through the write.
///
/// Every candidate needs its notification lock, even for a highlight-only
/// refund. If the event raised the candidate's highlight counter, the refund
/// also needs the highlight lock.
#[implement(super::Service)]
fn refund_inputs<'a>(
	&'a self,
	txn: &'a Txn,
	scope: Scope<'a>,
	candidate: &'a Candidate,
) -> impl Future<Output = RefundInputs> + Send + 'a {
	let Candidate { user, notifications, highlights } = candidate;
	let Scope { counters, redacted, redaction_count } = scope;
	let Redacted { room_id, thread_root, .. } = redacted;
	let key = counter_key(user, room_id, thread_root);

	debug_assert!(counters.covers(room_id, user), "{user} unlocked");
	debug_assert!(
		highlights.is_none() || counters.covers_highlight(room_id, user),
		"{user}'s highlights unlocked"
	);

	let count = |raised: &Option<Replies>, counts: &'a Arc<Map>| {
		OptionFuture::from(raised.map(|_| txn.get(counts, &key).map(counted_value)))
	};

	let counts = join(
		count(notifications, &self.db.userroomid_notificationcount),
		count(highlights, &self.db.userroomid_highlightcount),
	);

	let reads = &self.db.roomuserid_lastnotificationread;
	let thread_read = thread_root.map(|root| {
		txn.qry(reads, &(room_id, user, root))
			.map(read_stamp)
	});

	let room_read = txn.qry(reads, &(room_id, user)).map(read_stamp);
	let own = redaction_count.map(|count| {
		txn.qry(&self.db.useridcount_notification, &(user, count))
			.map(read_record)
	});

	let (thread_read, own) = (OptionFuture::from(thread_read), OptionFuture::from(own));

	join4(counts, thread_read, room_read, own).map(
		|((notifications, highlights), thread_read, room_read, own)| RefundInputs {
			notifications,
			highlights,
			thread_read: thread_read.flatten(),
			room_read,
			own: own.flatten(),
		},
	)
}

fn read_stamp(read: Result<Handle<'_>>) -> Option<u64> { read.deserialized().ok() }

fn read_record(record: Result<Handle<'_>>) -> Option<Notified> { record.deserialized().ok() }

#[implement(super::Service)]
fn lowered(
	&self,
	candidate: &Candidate,
	inputs: &RefundInputs,
	redacted: Redacted<'_>,
) -> Lowered {
	let Candidate { notifications, highlights, .. } = candidate;
	let notifications = lowered_counter(
		self.notifications(),
		inputs,
		redacted,
		notifications.zip(inputs.notifications),
	);

	let highlights =
		lowered_counter(self.highlights(), inputs, redacted, highlights.zip(inputs.highlights));

	Lowered { notifications, highlights }
}

fn lowered_counter(
	counter: Counter<'_>,
	inputs: &RefundInputs,
	redacted: Redacted<'_>,
	raised: Option<(Replies, u64)>,
) -> Option<u64> {
	let (replies, value) = raised?;

	// An absent or zero counter stays unwritten, so a cleared row is not recreated.
	let lowered = value.checked_sub(1)?;

	still_counted(counter, inputs, redacted, value, replies).then_some(lowered)
}

/// Whether a counter holding `value` under its lock still counts the redacted
/// event.
///
/// Every reset zeroes a whole counter, so it holds just its notifying events
/// since the last reset. A thread's own stamp dates that reset, because an
/// unthreaded receipt deletes the thread stamps as it clears their counts. The
/// room stamp dates it for the main timeline, but a main-timeline receipt also
/// moves it without clearing threads, so a thread event behind it is settled
/// by the thread's later events, the redaction's own notification among them
/// when push counted it in the thread.
fn still_counted(
	counter: Counter<'_>,
	inputs: &RefundInputs,
	redacted: Redacted<'_>,
	value: u64,
	replies: Replies,
) -> bool {
	let Redacted { count, thread_root, .. } = redacted;

	if thread_root.is_some()
		&& let Some(read) = inputs.thread_read
	{
		return count > read;
	}

	let past_room_read = inputs.room_read.is_none_or(|read| count > read);

	if past_room_read || thread_root.is_none() {
		return past_room_read;
	}

	// An undecided or unwalked thread keeps the event: a stamp lost to a receipt
	// that cleared this counter leaves only the redaction's own increment, and a
	// main-timeline receipt between preparation and staging leaves it one high
	// until a thread or unthreaded receipt clears it.
	let Replies::Raised(raised) = replies else {
		return false;
	};

	let own: usize = inputs
		.own
		.as_ref()
		.is_some_and(|own| own.actions.iter().any(counter.raises))
		.into();

	let limit = usize::try_from(value).unwrap_or(usize::MAX);

	raised.saturating_add(own) < limit
}

/// Stages one candidate's refund.
///
/// Its record always goes, so a later redaction of the event refunds nothing
/// again; only a counter with a lowered value is written.
#[implement(super::Service)]
fn stage_lowered(
	&self,
	txn: Txn,
	user: &UserId,
	redacted: Redacted<'_>,
	Lowered { notifications, highlights }: Lowered,
) -> Txn {
	let Redacted { room_id, count, thread_root, .. } = redacted;
	let txn = self.delete_record(txn, user, count);

	if notifications.is_none() && highlights.is_none() {
		return txn;
	}

	let key = counter_key(user, room_id, thread_root);

	[
		(&self.db.userroomid_notificationcount, notifications),
		(&self.db.userroomid_highlightcount, highlights),
	]
	.into_iter()
	.filter_map(|(counts, lowered)| lowered.map(|lowered| (counts, lowered)))
	.fold(txn, |mut txn, (counts, lowered)| {
		txn.raw_put(counts, &key, lowered);
		txn
	})
}

#[implement(super::Service)]
fn delete_record(&self, mut txn: Txn, user: &UserId, count: u64) -> Txn {
	txn.del(&self.db.useridcount_notification, (user, count));
	txn
}

#[cfg(test)]
mod tests;
