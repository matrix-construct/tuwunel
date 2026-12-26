//! Delayed events (MSC4140): events scheduled now and sent later.
//!
//! A scheduled event is three rows written in one batch: its record, a
//! due-time index entry, and an owner index entry. The worker sends each event
//! when it falls due through the ordinary append path, so events overdue at
//! startup go out on its first pass. Whatever the outcome, one batch then
//! replaces the three rows with a finalised record, and a crash between the
//! two steps can send an event twice. Finalised records are kept for about a
//! week, or less once their column reaches its size cap.

use std::{collections::BTreeMap, pin::pin, sync::Arc, time::Duration};

use async_trait::async_trait;
use futures::{
	Stream, StreamExt, TryFutureExt,
	future::{Either, select},
	stream::unfold,
};
use ruma::{
	EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, UserId,
	api::client::delayed_events::get_delayed_event::v1::Finalized,
	events::{TimelineEventType, room::member::MembershipState},
};
use serde::{Deserialize, Serialize};
use tokio::{sync::Notify, time::timeout};
use tuwunel_core::{
	Err, Error, Result, debug_warn, err, error, implement,
	result::NotFound,
	smallstr::SmallString,
	utils::{
		MutexMap, MutexMapGuard,
		rand::string_array,
		stream::{BroadbandExt, ReadyExt, TryIgnore, WidebandExt, automatic_width},
		time::{now_millis, until},
	},
	warn,
};
use tuwunel_database::{Deserialized, Ignore, Interfix, Json, Map};
use tuwunel_matrix::{
	StateKey,
	event::Sticky,
	pdu::{Content, DELAY_ID, PduBuilder},
};

use crate::{
	membership::{RemoteInvite, content_membership},
	rooms::timeline::Local,
	service::make_name,
	transaction_ids::{RoomScope, RoomTxn},
};

#[cfg(test)]
mod tests;

/// A `delay_id`, as this server issues it or a client names it.
///
/// One this server issued fits inline; a longer one, which only a client can
/// send, spills to the heap.
pub type DelayId = SmallString<[u8; DELAY_ID_LEN]>;

/// Schedules delayed events and sends them when they fall due.
///
/// The lock order is the user's lock, then an event's lock, then the room's
/// lock, never the reverse.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	db: Data,

	/// Serializes the operations on one `delay_id`.
	///
	/// An entry lives only while held, so its size is bounded by concurrent
	/// operations.
	locks: MutexMap<DelayId, ()>,

	/// Serializes admission and deactivation per user; an entry lives only while held.
	user_locks: MutexMap<OwnedUserId, ()>,

	/// Wakes the worker when a new event may fall due before its next pass.
	wake: Notify,
}

struct Data {
	delayid_event: Arc<Map>,
	delayid_finalised: Arc<Map>,
	dueat_delayid: Arc<Map>,
	userid_delayid: Arc<Map>,
}

/// A delayed event as stored, scheduled or finalised, and as reported to its
/// owner.
///
/// Fields are additive: a record missing a later field reads with its default.
#[derive(Debug, Deserialize, Serialize)]
pub struct Event {
	/// The user who scheduled the event and is its sender.
	pub user_id: OwnedUserId,

	/// The room the event is sent to.
	pub room_id: OwnedRoomId,

	/// The event's type.
	#[serde(rename = "type")]
	pub event_type: TimelineEventType,

	/// The state key of a state event, absent for a message event.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub state_key: Option<StateKey>,

	/// The content as the client sent it.
	pub content: Content,

	/// The target of a redaction, lifted into the top-level `redacts` field.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub redacts: Option<OwnedEventId>,

	/// The `origin_server_ts` an appservice asked for.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timestamp: Option<MilliSecondsSinceUnixEpoch>,

	/// The delay requested at scheduling, which a restart counts again.
	pub delay_ms: u64,

	/// When the event falls due, as Unix time in milliseconds.
	pub due_ms: u64,

	/// The outcome of a finalised event, absent while it is scheduled.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub finalised: Option<Finalized>,

	/// The MSC4354 sticky duration the event is sent with, bounded to an hour.
	///
	/// Stickiness starts when the event is sent, not when it was scheduled.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sticky_duration_ms: Option<u64>,
}

/// The limits a client is told about and held to.
///
/// Both come from the server configuration, and [`Service::limits`] reports
/// none while either is zero. The default, both zero, is how clients are told
/// that delayed events are disabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
	/// The longest delay a client may request, in milliseconds.
	pub max_delay_ms: u64,

	/// How many events one user may have scheduled at once.
	pub max_scheduled: usize,
}

// 32 alphanumerics carry about 190 random bits.
const DELAY_ID_LEN: usize = 32;

// Sent at once, so one wedged room cannot hold up the rest.
const SEND_WIDTH: usize = 8;

const MAX_WAIT: Duration = Duration::from_mins(1);

// How long a remote invite may hold a send slot awaiting its countersignature.
const INVITE_ANSWER_WITHIN: Duration = Duration::from_secs(30);

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		let db = Data {
			delayid_event: args.db["delayid_event"].clone(),
			delayid_finalised: args.db["delayid_finalised"].clone(),
			dueat_delayid: args.db["dueat_delayid"].clone(),
			userid_delayid: args.db["userid_delayid"].clone(),
		};

		Ok(Arc::new(Self {
			services: args.services.clone(),
			db,
			locks: MutexMap::new(),
			user_locks: MutexMap::new(),
			wake: Notify::new(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		if self.services.db.is_read_only() {
			return Ok(()); // Sent events could not have their rows deleted and would repeat.
		}

		self.due_events()
			.for_each_concurrent(SEND_WIDTH, async |(due, delay_id)| {
				self.send_scheduled(&delay_id, due).await;
			})
			.await;

		Ok(())
	}

	fn name(&self) -> &str { make_name(module_path!()) }
}

/// Returns the limits in force, or `None` while delayed events are disabled.
///
/// Either configured limit at zero disables the feature.
#[implement(Service)]
#[must_use]
pub fn limits(&self) -> Option<Limits> {
	let config = &self.services.config.rooms.delayed_events;
	let max_delay_ms = config.max_delay_s.saturating_mul(1000);
	let enabled = max_delay_ms > 0 && config.max_scheduled > 0;

	enabled.then_some(Limits {
		max_delay_ms,
		max_scheduled: config.max_scheduled,
	})
}

/// Refuses a user who already has `max_scheduled` events scheduled.
///
/// Callers hold the user's lock through the insert, so the count cannot be
/// overshot. At the cap, entries left by dropped records are reclaimed before
/// refusing. The refusal's `Retry-After` is the time until the user's next
/// event falls due, or one second when no event of theirs can be read.
#[implement(Service)]
pub async fn check_capacity(&self, user_id: &UserId, max_scheduled: usize) -> Result {
	let scheduled = self
		.db
		.userid_delayid
		.count_prefix(&(user_id, Interfix))
		.await;

	if scheduled < max_scheduled || self.reclaim_orphans(user_id).await < max_scheduled {
		return Ok(());
	}

	let due = self
		.next_due_of(user_id)
		.await
		.unwrap_or_default();

	Err(Error::limit_exceeded(
		until(Duration::from_millis(due)),
		"The maximum number of delayed events has been reached.",
	))
}

/// Returns the `delay_id` an earlier scheduling with this transaction stored.
///
/// The stored response is the `delay_id` itself, so a retried request answers
/// with the event it already scheduled.
#[implement(Service)]
pub async fn existing_txn(&self, txn: RoomTxn<'_>, event_type: &str) -> Result<Option<DelayId>> {
	self.services
		.transaction_ids
		.existing_room_txnid(txn, RoomScope::Delayed(event_type))
		.await
		.optional()?
		.map(|response| {
			str::from_utf8(&response)
				.map(DelayId::from)
				.map_err(|e| err!(Database("Unreadable delayed event transaction response: {e}")))
		})
		.transpose()
}

/// Stores a new scheduled event and returns its `delay_id`.
///
/// The client's transaction response, when given, commits in the same batch
/// as the event's rows. The worker is woken in case the event falls due
/// before its next pass.
#[implement(Service)]
pub fn schedule(&self, event: &Event, txn: Option<RoomTxn<'_>>) -> DelayId {
	let delay_id = DelayId::from(string_array::<DELAY_ID_LEN>().as_str());
	let event_type = event.event_type.to_cow_str();
	let response = txn.map(|txn| (txn, RoomScope::Delayed(&event_type)));

	self.insert(&delay_id, event, response);
	self.wake.notify_one();

	delay_id
}

/// Reads a scheduled or finalised event, as missing unless `owner` scheduled
/// it.
///
/// A tokenless management request passes no owner; anything that names one
/// is held to it. The finalised record is read only when no scheduled one is
/// found, since one batch writes it and deletes the scheduled rows.
#[implement(Service)]
pub async fn get(&self, delay_id: &str, owner: Option<&UserId>) -> Result<Event> {
	self.get_event(delay_id)
		.or_else(|_| read_event(&self.db.delayid_finalised, delay_id))
		.await
		.ok()
		.filter(|event| owner.is_none_or(|owner| owner == event.user_id))
		.ok_or_else(|| err!(Request(NotFound("No delayed event with this ID."))))
}

/// Reads a scheduled or finalised event, restricted to `owner`'s events when
/// one is given.
///
/// Unlike [`Service::get`], a storage or decoding fault is an error rather
/// than a missing event, for a caller that must not take a fault for the
/// event's end.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub async fn find(&self, delay_id: &str, owner: Option<&UserId>) -> Result<Option<Event>> {
	let event = match self.get_event(delay_id).await.present()? {
		| Some(event) => Some(event),
		| None => read_event(&self.db.delayid_finalised, delay_id)
			.await
			.present()?,
	};

	Ok(event.filter(|event| owner.is_none_or(|owner| owner == event.user_id)))
}

/// Streams the events a user has scheduled, with their `delay_id`s.
///
/// An index entry whose record is missing or unreadable is skipped.
#[implement(Service)]
pub fn scheduled<'a>(
	&'a self,
	user_id: &'a UserId,
) -> impl Stream<Item = (DelayId, Event)> + Send + 'a {
	self.owned_ids(user_id)
		.wide_filter_map(async |delay_id| {
			let event = self.get_event(&delay_id).await.ok()?;

			Some((delay_id, event))
		})
}

/// Counts a scheduled event's delay again from now.
///
/// The event keeps its `delay_id` and content; only its due time and its
/// due-time index entry move. A finalised event conflicts (MSC4140).
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn restart(&self, delay_id: &str, owner: Option<&UserId>) -> Result {
	let _lock = self.locks.lock(&DelayId::from(delay_id)).await;
	let event = self.get(delay_id, owner).await?;

	if let Some(finalised) = &event.finalised {
		return Err(conflict(finalised));
	}

	let old_due = event.due_ms;
	let event = Event {
		due_ms: now_millis().saturating_add(event.delay_ms),
		..event
	};

	self.reschedule(delay_id, &event, old_due);

	Ok(())
}

/// Cancels a scheduled event, so it can no longer be sent.
///
/// An event already cancelled, or whose send failed, cancels again without
/// effect; one already sent conflicts (MSC4140).
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn cancel(&self, delay_id: &str, owner: Option<&UserId>) -> Result {
	let _lock = self.locks.lock(&DelayId::from(delay_id)).await;
	let event = self.get(delay_id, owner).await?;

	match event.finalised {
		| Some(Finalized::Error { .. } | Finalized::Canceled { .. }) => Ok(()),
		| Some(ref finalised @ Finalized::Sent { .. }) => Err(conflict(finalised)),
		| None => {
			let finalized_ts = MilliSecondsSinceUnixEpoch::now();
			let finalised = Some(Finalized::Canceled { finalized_ts });

			self.finalise(delay_id, &Event { finalised, ..event });

			Ok(())
		},
	}
}

/// Sends a scheduled event now and finalises it whatever the outcome.
///
/// A failed send is never kept for another attempt, and its error is the one
/// an ordinary send returns; an event stored before a later step failed counts
/// as sent. An event already sent answers with its event ID again; one
/// cancelled, or whose send failed, conflicts (MSC4140).
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn send(&self, delay_id: &str, owner: Option<&UserId>) -> Result<OwnedEventId> {
	let _lock = self.locks.lock(&DelayId::from(delay_id)).await;
	let event = self.get(delay_id, owner).await?;

	match event.finalised {
		| None => self.send_and_finalise(delay_id, event).await,
		| Some(Finalized::Sent { event_id, .. }) => Ok(event_id),
		| Some(ref finalised @ (Finalized::Error { .. } | Finalized::Canceled { .. })) =>
			Err(conflict(finalised)),
	}
}

/// Removes every event a user has scheduled.
///
/// Called on deactivation, after the account's devices are removed; an index
/// entry whose record is already gone is dropped as well. A schedule holding
/// the user's lock inserts before the sweep starts; one taking it after the
/// sweep can still schedule. A send already holding its event's lock completes.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn remove_user(&self, user_id: &UserId) {
	let _user_lock = self.lock_user(user_id).await;

	self.owned_ids(user_id)
		.for_each_concurrent(automatic_width(), async |delay_id| {
			self.remove_owned(user_id, &delay_id).await;
		})
		.await;
}

/// Locks scheduling admission and deactivation for one user.
///
/// A schedule holds this lock from its capacity check through its insert,
/// and deactivation holds it through its sweep.
#[implement(Service)]
pub async fn lock_user(&self, user_id: &UserId) -> MutexMapGuard<OwnedUserId, ()> {
	self.user_locks.lock(user_id).await
}

/// Streams events as they fall due, until shutdown.
///
/// Each pass reads the due-time index up to now, passing over events whose
/// send is still in flight, then waits for the next deadline, a newly
/// scheduled event, or shutdown. A send that hangs holds one of the worker's
/// slots, never the passes after it.
#[implement(Service)]
fn due_events(&self) -> impl Stream<Item = (u64, DelayId)> + Send + '_ {
	unfold(None, async move |last: Option<u64>| {
		if let Some(last) = last {
			self.wait_for_due(last).await?;
		}

		let now = now_millis();

		Some((self.due_at(now), Some(now)))
	})
	.flatten()
}

/// Waits for the first deadline after `last`, a newly scheduled event, or
/// shutdown, returning `None` on shutdown.
///
/// The wait is capped, so a lost wake costs at most one more minute.
#[implement(Service)]
async fn wait_for_due(&self, last: u64) -> Option<()> {
	let wait = self
		.next_due_after(last)
		.await
		.map_or(MAX_WAIT, |due| Duration::from_millis(due.saturating_sub(now_millis())))
		.min(MAX_WAIT);

	let wake = timeout(wait, self.wake.notified());
	let shutdown = self.services.server.until_shutdown();

	match select(pin!(wake), pin!(shutdown)).await {
		| Either::Left(_) => Some(()),
		| Either::Right(_) => None,
	}
}

/// Streams the events due at `now` whose send is not already in flight.
///
/// One unreadable index entry is logged and passed over; nothing a single
/// row holds can end the worker.
#[implement(Service)]
fn due_at(&self, now: u64) -> impl Stream<Item = (u64, DelayId)> + Send + '_ {
	self.db
		.dueat_delayid
		.keys()
		.ready_take_while(move |key: &Result<(u64, &str)>| {
			key.as_ref().is_ok_and(|&(due, _)| due <= now) || key.is_err()
		})
		.ready_filter_map(|key| {
			key.inspect_err(|e| error!(%e, "Unreadable delayed event index entry"))
				.ok()
		})
		.map(|(due, delay_id)| (due, DelayId::from(delay_id)))
		.ready_filter(|(_, delay_id)| !self.locks.contains(delay_id))
}

/// Sends one due event, unless it moved or went since the index was read.
///
/// A due entry whose record is gone is deleted, and an unreadable record is
/// dropped with its due entry, so no row can stall the worker. A refusal by
/// the room's rules has no remedy, so only a server fault logs in a release
/// build.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn send_scheduled(&self, delay_id: &DelayId, due: u64) {
	let _lock = self.locks.lock(delay_id).await;
	let event = match self.get_event(delay_id).await {
		| Ok(event) if event.due_ms == due => event,
		| Ok(_) => return,
		| Err(e) if e.is_not_found() => return self.drop_due(delay_id, due),
		| Err(e) => {
			error!(%delay_id, %e, "Dropping unreadable delayed event");
			return self.drop_due(delay_id, due);
		},
	};

	let user_id = event.user_id.clone();

	self.send_and_finalise(delay_id, event)
		.await
		.inspect_err(|e| log_send_error(delay_id, &user_id, e, None))
		.ok();
}

/// Sends an event, then finalises it with the outcome.
///
/// Sending first means a crash between the two steps repeats the event rather
/// than losing it.
#[implement(Service)]
async fn send_and_finalise(&self, delay_id: &str, event: Event) -> Result<OwnedEventId> {
	let result = self.append(delay_id, &event).await;
	let finalised = Some(outcome(&result));

	self.finalise(delay_id, &Event { finalised, ..event });

	result
}

/// Appends an event through the ordinary local send path.
///
/// A suspended sender is refused here, since the suspension may postdate the
/// scheduling. So is a join to a room the server has banned since, checked
/// under the room's lock, which a ban takes too: the join is either refused or
/// stored in time for the ban to undo it. A member invite to a user on another
/// server goes through the invite handshake, as an immediate send does, so a
/// refusal from that server, or no answer within `INVITE_ANSWER_WITHIN`,
/// becomes the outcome.
///
/// The event names its delay ID in its unsigned data, under the unstable and
/// the stable key, which the serving paths show to its sender alone (MSC4140).
/// Once the event is stored, the append succeeds even if a later step, such as
/// thread indexing, fails.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn append(&self, delay_id: &str, event: &Event) -> Result<OwnedEventId> {
	let Event { user_id, room_id, .. } = event;

	if self.services.users.is_suspended(user_id).await {
		return Err!(Request(UserSuspended("Cannot send delayed events while suspended.")));
	}

	let unsigned = [DELAY_ID, "delay_id"].map(|key| (key.to_owned(), delay_id.into()));
	let pdu = PduBuilder {
		event_type: event.event_type.clone(),
		content: event.content.clone(),
		unsigned: Some(BTreeMap::from(unsigned)),
		state_key: event.state_key.clone(),
		redacts: event.redacts.clone(),
		timestamp: event.timestamp,
		sticky: event.sticky(),
	};

	let state_lock = self.services.state.mutex.lock(room_id).await;

	if event.is_own_join() {
		self.services
			.membership
			.check_room_ban(user_id, room_id)
			.await?;
	}

	let (event_id, appended) = match self.services.membership.remote_invitee(&pdu) {
		| Some(invitee) =>
			self.services
				.membership
				.federate_invite(RemoteInvite {
					sender: user_id,
					invitee: &invitee,
					room_id,
					invite: pdu,
					state_lock,
					answer_within: Some(INVITE_ANSWER_WITHIN),
				})
				.await?,
		| None => {
			let local = Local {
				sender: user_id,
				room_id,
				client_txn: None,
				state_lock: &state_lock,
				ask_antispam: true,
			};

			self.services
				.timeline
				.build_and_store_pdu(pdu, local)
				.await?
		},
	};

	appended
		.inspect_err(|e| log_send_error(delay_id, user_id, e, Some(&event_id)))
		.ok();

	Ok(event_id)
}

/// The MSC4354 sticky object the event is sent with.
///
/// Only the requested duration is stored, so the object is rebuilt when the
/// event is sent; an event stored without one is not sticky.
#[implement(Event)]
#[must_use]
pub fn sticky(&self) -> Option<Sticky> {
	self.sticky_duration_ms
		.map(|duration_ms| Sticky { duration_ms })
}

/// Whether the event joins its own sender to the room.
///
/// A joined user's profile change is such an event too.
#[implement(Event)]
fn is_own_join(&self) -> bool {
	self.event_type == TimelineEventType::RoomMember
		&& self.state_key.as_deref() == Some(self.user_id.as_str())
		&& content_membership(&self.content) == Some(MembershipState::Join)
}

/// Logs a failed send, at warning level only when the server is at fault.
///
/// An `event_id` names an event stored before a later step of its send failed.
fn log_send_error(delay_id: &str, user_id: &UserId, error: &Error, event_id: Option<&EventId>) {
	match error.status_code().is_server_error() {
		| true => warn!(%delay_id, %user_id, %error, ?event_id, "Delayed event send failed"),
		| false =>
			debug_warn!(%delay_id, %user_id, %error, ?event_id, "Delayed event send failed"),
	}
}

/// Removes one of a user's events during deactivation.
///
/// An owner index entry whose record is gone or unreadable is deleted with
/// that record; the worker drops its due entry when it falls due.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn remove_owned(&self, user_id: &UserId, delay_id: &DelayId) {
	let _lock = self.locks.lock(delay_id).await;

	match self.get_event(delay_id).await {
		| Ok(event) => self.remove(delay_id, &event.user_id, event.due_ms),
		| Err(_) => self.drop_owned(user_id, delay_id),
	}
}

/// Deletes a user's owner index entries whose record is gone or unreadable,
/// and counts the events left.
///
/// It runs only at the cap, so an entry the worker could not clean up after a
/// dropped record cannot hold one of the user's slots for good.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
async fn reclaim_orphans(&self, user_id: &UserId) -> usize {
	self.owned_ids(user_id)
		.broad_filter_map(async |delay_id| {
			let _lock = self.locks.lock(&delay_id).await;

			self.get_event(&delay_id)
				.await
				.inspect_err(|_| self.drop_owned(user_id, &delay_id))
				.ok()
		})
		.count()
		.await
}

/// Returns when the first event due after `now` falls due.
///
/// The worker sleeps until then, so an unreadable entry is logged and read as
/// no event at all.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn next_due_after(&self, now: u64) -> Option<u64> {
	let keys = self
		.db
		.dueat_delayid
		.keys_from(&(now.saturating_add(1),))
		.map(|key| {
			key.inspect_err(|e| error!(%e, "Unreadable delayed event index entry"))
				.map(|(due, _): (u64, Ignore)| due)
				.ok()
		});

	pin!(keys).next().await.flatten()
}

/// Returns when the user's next event falls due.
///
/// It sets the `Retry-After` of a refusal at capacity, so it reads only that
/// user's events.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn next_due_of(&self, user_id: &UserId) -> Option<u64> {
	self.owned_ids(user_id)
		.broad_filter_map(async |delay_id| self.get_event(&delay_id).await.ok())
		.ready_fold(None, |next: Option<u64>, event| {
			Some(next.map_or(event.due_ms, |next| next.min(event.due_ms)))
		})
		.await
}

#[implement(Service)]
fn owned_ids<'a>(&'a self, user_id: &'a UserId) -> impl Stream<Item = DelayId> + Send + 'a {
	self.db
		.userid_delayid
		.keys_prefix(&(user_id, Interfix))
		.ignore_err()
		.map(|(_, delay_id): (Ignore, &str)| DelayId::from(delay_id))
}

#[implement(Service)]
#[tracing::instrument(level = "trace", skip(self))]
async fn get_event(&self, delay_id: &str) -> Result<Event> {
	read_event(&self.db.delayid_event, delay_id).await
}

async fn read_event(map: &Arc<Map>, delay_id: &str) -> Result<Event> {
	map.get(delay_id)
		.await
		.deserialized()
		.map(|Json(event): Json<Event>| event)
}

/// Writes a new event's rows and its transaction response in one batch.
///
/// Committing the response with the rows means a retried request finds both
/// or neither.
#[implement(Service)]
fn insert(&self, delay_id: &str, event: &Event, response: Option<(RoomTxn<'_>, RoomScope<'_>)>) {
	let mut batch = self.services.db.txn();

	batch.raw_put(&self.db.delayid_event, delay_id, Json(event));
	batch.put_raw(&self.db.dueat_delayid, (event.due_ms, delay_id), []);
	batch.put_raw(&self.db.userid_delayid, (&event.user_id, delay_id), []);

	if let Some((txn, scope)) = response {
		self.services
			.transaction_ids
			.add_room_txnid_batch(&mut batch, txn, scope, delay_id.as_bytes());
	}

	batch.execute();
}

#[implement(Service)]
fn reschedule(&self, delay_id: &str, event: &Event, old_due: u64) {
	let mut batch = self.services.db.txn();

	batch.raw_put(&self.db.delayid_event, delay_id, Json(event));
	batch.del(&self.db.dueat_delayid, (old_due, delay_id));
	batch.put_raw(&self.db.dueat_delayid, (event.due_ms, delay_id), []);
	batch.execute();
}

/// Replaces a scheduled event's rows with its finalised record in one batch.
///
/// A reader that misses the scheduled record therefore finds the finalised
/// one, and the worker, which reads scheduled records alone, never sends it.
#[implement(Service)]
fn finalise(&self, delay_id: &str, event: &Event) {
	let mut batch = self.services.db.txn();

	batch.raw_put(&self.db.delayid_finalised, delay_id, Json(event));
	batch.del_raw(&self.db.delayid_event, delay_id);
	batch.del(&self.db.dueat_delayid, (event.due_ms, delay_id));
	batch.del(&self.db.userid_delayid, (&event.user_id, delay_id));
	batch.execute();
}

#[implement(Service)]
fn remove(&self, delay_id: &str, user_id: &UserId, due: u64) {
	let mut batch = self.services.db.txn();

	batch.del_raw(&self.db.delayid_event, delay_id);
	batch.del(&self.db.dueat_delayid, (due, delay_id));
	batch.del(&self.db.userid_delayid, (user_id, delay_id));
	batch.execute();
}

#[implement(Service)]
fn drop_due(&self, delay_id: &str, due: u64) {
	let mut batch = self.services.db.txn();

	batch.del_raw(&self.db.delayid_event, delay_id);
	batch.del(&self.db.dueat_delayid, (due, delay_id));
	batch.execute();
}

#[implement(Service)]
fn drop_owned(&self, user_id: &UserId, delay_id: &str) {
	let mut batch = self.services.db.txn();

	batch.del_raw(&self.db.delayid_event, delay_id);
	batch.del(&self.db.userid_delayid, (user_id, delay_id));
	batch.execute();
}

fn conflict(finalised: &Finalized) -> Error {
	match finalised {
		| Finalized::Sent { .. } => err!(Conflict("The delayed event has already been sent.")),
		| Finalized::Error { .. } | Finalized::Canceled { .. } =>
			err!(Conflict("The delayed event has already been cancelled.")),
	}
}

/// Records a send's outcome with the time it was finalised.
///
/// A failure keeps the error body an ordinary send answers with, so a remote's
/// error the response would withhold stays out of the record as well.
fn outcome(result: &Result<OwnedEventId>) -> Finalized {
	let finalized_ts = MilliSecondsSinceUnixEpoch::now();

	match result {
		| Ok(event_id) => Finalized::Sent { finalized_ts, event_id: event_id.clone() },
		| Err(e) => Finalized::Error { finalized_ts, error: e.client_body() },
	}
}
