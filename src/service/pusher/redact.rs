//! Takes a redacted event back out of the unread counts it raised.
//!
//! The counters only ever grow on append and drop to zero on a receipt, so a
//! redacted event would otherwise stay counted until the user reads past it.

use std::{convert::identity, sync::Arc};

use futures::{
	FutureExt, StreamExt,
	future::{join, join3},
};
use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId, OwnedRoomId, OwnedUserId, UserId, push::Action,
};
use tuwunel_core::{
	Result, debug_warn, implement,
	utils::{BoolExt, IterStream, OptionExt, result::NotFound, stream::BroadbandExt},
};
use tuwunel_database::{Deserialized, Handle, Map, Txn};
use tuwunel_matrix::pdu::{Count, Pdu, PduId, RawPduId};

use super::{
	Counters, Notified,
	counters::{counted_value, counter_key},
	notification::UNTHREADED,
};
use crate::rooms::state::Joins;

/// A redacted event's refund, read before the redaction takes its counter
/// locks.
///
/// It holds each local member with a notification record for the event.
/// Membership reflects any replay staged with the redaction. Staging reads the
/// counters and the receipt stamps through the write.
pub(crate) struct Refund {
	room_id: OwnedRoomId,
	count: u64,
	thread_root: Option<OwnedEventId>,
	candidates: Vec<Candidate>,
}

/// A member holding a notification record for the redacted event, and the
/// counters its actions raised.
///
/// Staging deletes the record even when neither counter falls.
struct Candidate {
	user: OwnedUserId,
	notifications: bool,
	highlights: bool,
}

/// The lowered value of each counter a candidate's refund writes.
///
/// `None` skips the write: an unraised or cleared counter, or one no longer
/// counting the event.
struct Lowered {
	notifications: Option<u64>,
	highlights: Option<u64>,
}

/// Reads a redacted event's refund before the redaction takes its counter
/// locks.
///
/// Each local member's notification record for the event goes, and the counts
/// it raised drop by one while they still count it. Only an append and a
/// redaction of the event write the records, so the event's guard keeps them
/// stable until the redaction commits.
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
	let PduId { count: Count::Normal(count), .. } = PduId::from(*pdu_id) else {
		return None;
	};

	let pdu = Pdu::from_object_and_eventid(event_id, pdu)
		.inspect_err(|error| debug_warn!(%event_id, %error, "Redacted event kept its counts"))
		.ok()?;

	let thread_root = self.services.threads.get_thread_id(&pdu).await;
	let candidates: Vec<_> = self
		.local_members(&pdu.room_id, joins)
		.map(ToOwned::to_owned)
		.broad_filter_map(|user| self.candidate(user, count))
		.collect()
		.await;

	candidates.is_empty().is_false().then(|| Refund {
		room_id: pdu.room_id,
		count,
		thread_root,
		candidates,
	})
}

/// Reads one member's notification record for the redacted event.
///
/// A member whose record is unreadable is left out, keeping its counts.
#[implement(super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn candidate(&self, user: OwnedUserId, count: u64) -> Option<Candidate> {
	let Notified { actions, .. } = self
		.db
		.useridcount_notification
		.qry(&(&user, count))
		.await
		.deserialized()
		.ok()?;

	Some(Candidate {
		user,
		notifications: actions.iter().any(Action::should_notify),
		highlights: actions.iter().any(Action::is_highlight),
	})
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
		.filter(|candidate| candidate.highlights)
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
/// refunds nothing. Every read is built before the first await, since a
/// closure holding the write across an await would not be `Send`, and the
/// verdicts are collected before the first staged write, which ends the reads'
/// borrow of it.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn stage_refund(&self, txn: Txn, counters: &Counters, refund: &Refund) -> Txn {
	let reads: Vec<_> = refund
		.candidates
		.iter()
		.map(|candidate| {
			self.lowered(&txn, counters, refund, candidate)
				.map(move |lowered| (candidate, lowered))
		})
		.collect();

	let lowered: Vec<_> = reads
		.into_iter()
		.stream()
		.broad_then(identity)
		.collect()
		.await;

	lowered
		.into_iter()
		.fold(txn, |txn, (candidate, lowered)| {
			self.stage_lowered(txn, refund, &candidate.user, lowered)
		})
}

/// Reads one candidate's counters and receipt stamps through the write, and
/// lowers each raised counter that still counts the event.
///
/// Every reset zeroes a whole counter, so it holds its notifying events since
/// the last one, and the event is among them when it is later than that reset's
/// stamp. The main timeline's last reset is the room's stamp. A thread's is its
/// own stamp, else the kept unthreaded stamp, else the room's. An unthreaded
/// reset deletes the first two, so while neither exists no main-timeline reset
/// has moved the room's stamp past it. An absent or zero counter stays
/// unwritten, so a cleared row is not recreated.
#[implement(super::Service)]
fn lowered<'a>(
	&'a self,
	txn: &'a Txn,
	counters: &Counters,
	Refund { room_id, count, thread_root, .. }: &'a Refund,
	Candidate { user, notifications, highlights }: &'a Candidate,
) -> impl Future<Output = Lowered> + Send + use<'a> {
	debug_assert!(counters.covers(room_id, user), "{user} unlocked");
	debug_assert!(
		!highlights || counters.covers_highlight(room_id, user),
		"{user}'s highlights unlocked"
	);

	let key = counter_key(user, room_id, thread_root.as_deref());
	let value = |raised: &bool, counts: &'a Arc<Map>| {
		raised.then_async(|| txn.get(counts, &key).map(counted_value))
	};

	let values = join(
		value(notifications, &self.db.userroomid_notificationcount),
		value(highlights, &self.db.userroomid_highlightcount),
	);

	let reads = &self.db.roomuserid_lastnotificationread;
	let room_read = txn.qry(reads, &(room_id, user)).map(read_stamp);
	let stamp = |root: &'a str| {
		txn.qry(reads, &(room_id, user, root))
			.map(read_stamp)
	};

	let thread_read = thread_root.as_ref().map_async(|root| {
		join(stamp(root.as_str()), stamp(UNTHREADED)).map(|(own, unthreaded)| own.or(unthreaded))
	});

	join3(values, thread_read, room_read).map(
		|((notifications, highlights), thread_read, room_read)| {
			let read = thread_read.flatten().or(room_read);
			let counted = read.is_none_or(|read| *count > read);
			let lower = |value: u64| counted.and_then(|| value.checked_sub(1));

			Lowered {
				notifications: notifications.and_then(lower),
				highlights: highlights.and_then(lower),
			}
		},
	)
}

/// Decodes a receipt stamp as read, `None` only when it is absent.
///
/// A stamp that fails to read is taken as newer than every event, so the event
/// stays counted until the next receipt.
fn read_stamp(read: Result<Handle<'_>>) -> Option<u64> {
	read.deserialized()
		.present()
		.unwrap_or(Some(u64::MAX))
}

/// Stages one candidate's refund.
///
/// Its record always goes, so a later redaction of the event refunds nothing
/// again; only a counter with a lowered value is written.
#[implement(super::Service)]
fn stage_lowered(
	&self,
	txn: Txn,
	Refund { room_id, count, thread_root, .. }: &Refund,
	user: &UserId,
	Lowered { notifications, highlights }: Lowered,
) -> Txn {
	let txn = self.delete_record(txn, user, *count);

	if notifications.is_none() && highlights.is_none() {
		return txn;
	}

	let key = counter_key(user, room_id, thread_root.as_deref());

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
