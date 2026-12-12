//! Replaces accepted timeline events with their room-version redacted form.
//!
//! Redaction can retain the original JSON for operators and removes searchable
//! or relational content before overwriting the accepted row. These side
//! effects are coordinated under the caller's room timeline guard.

use std::mem::take;

use futures::{FutureExt, future::join};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedRoomId, OwnedUserId,
	RoomId,
	canonical_json::{RedactedBecause, redact_in_place},
	events::TimelineEventType,
	room_version_rules::RedactionRules,
};
use tuwunel_core::{
	Result, err, implement,
	utils::{
		BoolExt, OptionExt,
		result::{LogErr, NotFound},
		to_canonical_object,
	},
};
use tuwunel_database::{Deserialized, Txn};
use tuwunel_matrix::{
	event::Event,
	pdu::{PRIVATE_UNSIGNED, PduCount, PduEvent, RawPduId},
};

use super::{Position, Rewrite};
use crate::{
	integrity::leading_json,
	pusher::{Counters, Placed, Refund},
	rooms::{
		obligations::Staging,
		search::stored_indexed_text,
		short::ShortRoomId,
		state::Joins,
		threads::{RedactedRoot, ReplyRoot, roots_once_redacted, thread_bundle_mut, thread_root},
		timeline::RoomMutexGuard,
	},
};

/// A redaction event's effect on the event it redacts, read before the event
/// takes its count.
///
/// Its refund names the counter pairs the append locks with its own.
pub(super) struct Redaction {
	target: OwnedEventId,
	shortroomid: ShortRoomId,

	/// What the redaction of an accepted target writes; `None` for a target
	/// outside the timeline, which gets only the withheld sticky marker.
	accepted: Option<Accepted>,
}

/// A redaction of an accepted target, read before the redaction's write.
///
/// Staging reuses these decisions once the counter locks are held, and reads
/// the target's row again through the write.
struct Accepted {
	pdu_id: RawPduId,
	rules: RedactionRules,

	/// The target's original is due to be retained.
	retains: bool,

	/// The target's bundled thread summary is kept, unless the target names
	/// itself as its thread root.
	keep_thread: bool,

	/// Push counted the redaction in the target's thread, where its own
	/// notification is one of the thread's later events.
	own_in_thread: bool,

	/// The unread counts the target raised, which the redaction takes back.
	refund: Option<Refund>,

	/// The target's thread root, when the target is one of its replies.
	root: Option<ReplyRoot>,
}

/// What a redaction of an accepted target stages, once every fallible read is
/// done.
///
/// It pairs the target's row as the write read it with its redacted form.
struct Writes<'a, 'b> {
	target: &'a EventId,
	pdu_id: &'a RawPduId,

	/// The target's row as the write read it, unredacted.
	pdu: &'a CanonicalJsonObject,
	retain: bool,
	refund: Option<&'a Refund>,
	redacted: &'a CanonicalJsonObject,
	rewrite: Rewrite<'a, 'b>,
}

/// What a redaction's staging takes from the write it joins.
///
/// The redaction's position lets the refund weigh the notification push
/// counted for it in the target's thread.
pub(super) struct StagingContext<'a, 'b, E> {
	pub(super) counters: &'a Counters,

	/// Lent to the adoption record, whose run waits for the count it holds.
	pub(super) staging: &'a mut Staging<'b>,

	/// The redaction event.
	pub(super) reason: &'a E,

	/// The redaction's placed row, when its append stages it; `None` for a
	/// redaction applied without its event.
	pub(super) placed: Option<Placed<'a>>,
}

/// What a read of a redaction's target takes besides the target, each part
/// optional.
///
/// A stored reason bounds the latest-reply search, and an appended one brings
/// the thread push counted it in and its replay's joined-member changes.
#[derive(Clone, Copy, Default)]
struct TargetContext<'a, 'j> {
	/// The stored reason's position, immediately above where the latest-reply
	/// search starts.
	below: Option<PduCount>,

	/// The thread push counted the redaction in.
	pushed_in: Option<&'a EventId>,

	/// The joined-member changes of a replay staged with the redaction.
	joins: Option<&'a Joins<'j>>,
}

/// What recording a redaction on the event it redacts would do.
///
/// The unrecorded redactions check decides each redaction through this without
/// writing, where `restore_redaction` decides and writes under the room's lock.
pub(crate) enum Restoration {
	/// Recording it would rewrite the event's row.
	Due,

	/// Recording it would leave the event as it is.
	Moot,

	/// A timeline mapping the decision reads does not decode as a PDU id.
	Malformed,

	/// The event's row is missing or does not decode as the repair reads it, the
	/// event does not take the redaction, or the redaction does not convert to
	/// canonical JSON.
	Unreadable,
}

/// Reads what a redaction event does to the event it redacts, before the
/// event takes its count.
///
/// Returns `None` for an event that is not a redaction, names no target, or
/// may not redact it, judged by the federation rule of `user_can_redact` that
/// soft-fail admitted it under. A redaction naming itself is `None` too: only
/// room versions 1 and 2 let an origin choose an event ID, and the redaction's
/// own row is not yet in the timeline for it to find.
///
/// Eligibility is read from the room's current state, before the event's write
/// installs any state it adopts. `pushed_in` is the thread push counted the
/// redaction in. The refund reads the room's members with `joins`, the
/// joined-member changes of a replay staged with the redaction, applied.
#[implement(super::Service)]
pub(super) async fn prepare_redaction(
	&self,
	pdu: &PduEvent,
	shortroomid: ShortRoomId,
	pushed_in: Option<&EventId>,
	joins: Option<&Joins<'_>>,
) -> Result<Option<Redaction>> {
	if *pdu.kind() != TimelineEventType::RoomRedaction {
		return Ok(None);
	}

	let room_rules = self
		.services
		.state
		.get_room_version_rules(pdu.room_id())
		.await?;

	let Some(redacts_id) = pdu
		.redacts_id(&room_rules)
		.filter(|redacts_id| redacts_id != pdu.event_id())
	else {
		return Ok(None);
	};

	// A local send already passed the stricter same-sender rule when built.
	let may_redact = self
		.services
		.state_accessor
		.user_can_redact(&redacts_id, pdu.sender(), pdu.room_id(), true)
		.await?;

	let context = TargetContext { pushed_in, joins, ..Default::default() };

	may_redact
		.then_async(|| self.prepare_target(redacts_id, shortroomid, context))
		.map(Option::transpose)
		.await
}

/// Applies a redaction without appending the redaction event, in a write of
/// its own.
///
/// No reply of the reason's own counts among the target's thread's later
/// replies, and a stored reason's position bounds the latest-reply search.
/// Returns the target's PDU ID when it stages the adoption record.
#[cfg(test)]
#[implement(super::Service)]
pub(crate) async fn redact_pdu<E: Event + Send + Sync>(
	&self,
	event_id: &EventId,
	reason: &E,
	shortroomid: ShortRoomId,
	_state_lock: &RoomMutexGuard,
	staging: &mut Staging<'_>,
) -> Result<Option<RawPduId>> {
	let _insert = self.mutex_insert.lock(reason.room_id()).await;
	let below = self
		.get_pdu_count(reason.event_id())
		.map(Result::ok)
		.await;

	let context = TargetContext { below, ..Default::default() };
	let redaction = self
		.prepare_target(event_id.to_owned(), shortroomid, context)
		.await?;

	let counters = self
		.services
		.pusher
		.lock_counter_classes(redaction.notified(), redaction.highlighted())
		.await;

	let context = StagingContext {
		counters: &counters,
		staging,
		reason,
		placed: None,
	};

	let (txn, redacted) = self
		.stage_redaction(self.db.db.txn(), redaction, context)
		.await;

	txn.execute();
	redacted
}

/// Reads a redaction of `target` before the redaction's write.
///
/// A target with no accepted PDU ID gets only the withheld sticky redaction
/// marker; a failed read of the ID, of the target's row or room version, or of
/// whether its original is retained fails the redaction before anything is
/// staged. For an accepted target this reads the refund of its unread counts,
/// its thread root's row key and the root's latest-reply search; staging reads
/// the root's row again, since the event's own thread recording may rewrite
/// its summary. The search starts immediately before a stored reason's
/// position, `below`. During an append the reason has no stored position yet,
/// so the search starts at the newest row.
#[implement(super::Service)]
#[tracing::instrument(name = "redaction", level = "debug", skip(self, joins))]
async fn prepare_target(
	&self,
	target: OwnedEventId,
	shortroomid: ShortRoomId,
	TargetContext { below, pushed_in, joins }: TargetContext<'_, '_>,
) -> Result<Redaction> {
	let pdu_id = self.get_pdu_id(&target).await;

	#[cfg(test)]
	let pdu_id = self.redaction_target.read(pdu_id);

	let Some(pdu_id) = pdu_id.present()? else {
		return Ok(Redaction { target, shortroomid, accepted: None });
	};

	let pdu = self
		.get_pdu_json_from_id(&pdu_id)
		.await
		.map_err(|e| {
			err!(Database(error!(?pdu_id, ?target, ?e, "PDU ID points to invalid PDU.")))
		})?;

	let retains = self.services.retention.retains(&target).await?;
	let room_id: &RoomId = pdu.get("room_id").try_into()?;
	let room_version_id = self
		.services
		.state
		.get_room_version(room_id)
		.await?;

	let rules = room_version_id.rules().ok_or_else(|| {
		err!(Request(UnsupportedRoomVersion(
			"Cannot redact event for unknown room version {room_version_id:?}."
		)))
	})?;

	let root_event_id = pdu.get("content").and_then(thread_root);
	let root_id = root_event_id.as_deref();
	let keep_thread = root_id != Some(&*target);
	let (refund, root) = join(
		self.services
			.pusher
			.prepare_refund(&pdu_id, &target, pdu, joins),
		root_id.map_async(|root| {
			self.services
				.threads
				.reply_root(root, &pdu_id, &target, below)
		}),
	)
	.await;

	let own_in_thread = refund
		.as_ref()
		.is_some_and(|refund| refund.counted_in(pushed_in));

	let accepted = Accepted {
		pdu_id,
		rules: rules.redaction,
		retains,
		keep_thread,
		own_in_thread,
		refund,
		root: root.flatten(),
	};

	Ok(Redaction {
		target,
		shortroomid,
		accepted: Some(accepted),
	})
}

/// Returns the notification counter pairs the redaction's refund locks.
///
/// The append takes them in its one acquisition, before the event's count.
#[implement(Redaction)]
pub(super) fn notified(&self) -> impl Iterator<Item = (OwnedRoomId, OwnedUserId)> + Send + '_ {
	self.refund()
		.into_iter()
		.flat_map(Refund::notified)
}

/// Returns the highlight counter pairs the redaction's refund locks.
///
/// The append takes them in its one acquisition, before the event's count.
#[implement(Redaction)]
pub(super) fn highlighted(&self) -> impl Iterator<Item = (OwnedRoomId, OwnedUserId)> + Send + '_ {
	self.refund()
		.into_iter()
		.flat_map(Refund::highlighted)
}

#[implement(Redaction)]
fn refund(&self) -> Option<&Refund> {
	self.accepted
		.as_ref()
		.and_then(|accepted| accepted.refund.as_ref())
}

/// Stages a prepared redaction in the event's write, under the counter locks
/// its refund named.
///
/// The target's row and its thread root's are read through the write, so they
/// show the event's own thread recording. The target's row is staged last, so
/// its redaction wins when it names itself as its thread root. A failed read
/// of the target, or a target the redaction algorithm rejects, stages nothing
/// and is returned. Returns the target's PDU ID when it stages the adoption
/// record, for the caller to run once `staging` retires its count.
#[implement(super::Service)]
#[tracing::instrument(name = "redact", level = "debug", skip_all)]
pub(super) async fn stage_redaction<E: Event + Send + Sync>(
	&self,
	txn: Txn,
	Redaction { target, shortroomid, accepted }: Redaction,
	StagingContext { counters, staging, reason, placed }: StagingContext<'_, '_, E>,
) -> (Txn, Result<Option<RawPduId>>) {
	let Some(accepted) = accepted else {
		return (self.stage_unknown(txn, shortroomid, &target), Ok(None));
	};

	let Accepted {
		pdu_id,
		rules,
		retains,
		keep_thread,
		own_in_thread,
		refund,
		root,
	} = accepted;

	let pdu = match self.pdu_json_in(&txn, &pdu_id).await {
		| Ok(pdu) => pdu,
		| Err(e) => {
			let error =
				err!(Database(error!(?pdu_id, ?target, ?e, "PDU ID points to invalid PDU.")));

			return (txn, Err(error));
		},
	};

	// Read before redaction strips `m.relates_to` and the indexed words.
	let indexed = stored_indexed_text(&pdu);
	let adopts = roots_once_redacted(&pdu);
	let because = redacted_because(reason.to_canonical_object());
	let redacted = match redact_keeping_thread(pdu.clone(), keep_thread, &rules, because) {
		| Ok(redacted) => redacted,
		| Err(error) => return (txn, Err(error)),
	};

	let root = root
		.map(|root| (self.pdu_json_in(&txn, root.id()), root))
		.map_async(|(json, root)| self.redacted_root(json, root, &target, reason))
		.map(Option::flatten)
		.await;

	let rewrite = Rewrite {
		root,
		indexed: indexed.as_deref(),
		adoption: adopts.then_some(staging),
	};

	let redaction_position = placed
		.filter(|_| own_in_thread)
		.map(|placed| placed.pdu_id);

	let writes = Writes {
		target: &target,
		pdu_id: &pdu_id,
		pdu: &pdu,
		retain: retains,
		refund: refund.as_ref(),
		redacted: &redacted,
		rewrite,
	};

	let txn = self
		.stage_redacted(txn, writes, counters, redaction_position)
		.await;

	(txn, Ok(adopts.then_some(pdu_id)))
}

/// Stages the withheld sticky redaction marker of a target outside the
/// timeline.
///
/// The marker refuses the target's promotion should it arrive later as a
/// withheld sticky event.
#[implement(super::Service)]
fn stage_unknown(&self, mut txn: Txn, shortroomid: ShortRoomId, target: &EventId) -> Txn {
	self.services
		.sticky
		.mark_redacted(&mut txn, shortroomid, target);

	txn
}

/// Reads an accepted event's row through a write.
///
/// A row the write staged takes precedence, so the caller sees the event's own
/// thread recording.
#[implement(super::Service)]
fn pdu_json_in<'a>(
	&'a self,
	txn: &'a Txn,
	pdu_id: &RawPduId,
) -> impl Future<Output = Result<CanonicalJsonObject>> + Send + use<'a> {
	txn.get(&self.db.pduid_pdu, pdu_id)
		.map(Deserialized::deserialized)
}

/// Rewrites the target's thread root for the redaction, from the root's row as
/// the write reads it.
///
/// A missing row leaves the root as it is, and a failed read is logged and
/// does the same.
#[implement(super::Service)]
async fn redacted_root<E: Event + Send + Sync>(
	&self,
	json: impl Future<Output = Result<CanonicalJsonObject>>,
	root: ReplyRoot,
	target: &EventId,
	reason: &E,
) -> Option<RedactedRoot> {
	let json = json
		.map(|row| row.present().log_err().ok().flatten())
		.await?;

	self.services
		.threads
		.redacted_reply_root(root, json, target, reason)
		.await
}

/// Stages a redaction's writes to an accepted target, once its redacted form
/// is computed.
///
/// The retained original, the typed relation's delete, the refund and the
/// sticky row's removal go first, then the rewrite, which stages the target's
/// row last.
#[implement(super::Service)]
async fn stage_redacted(
	&self,
	mut txn: Txn,
	Writes {
		target,
		pdu_id,
		pdu,
		retain,
		refund,
		redacted,
		rewrite,
	}: Writes<'_, '_>,
	counters: &Counters,
	redaction_position: Option<RawPduId>,
) -> Txn {
	if retain {
		self.services
			.retention
			.stage_original(&mut txn, target, pdu);
	}

	self.services
		.pdu_metadata
		.stage_typed_relation_delete(&mut txn, pdu_id, pdu)
		.await;

	if let Some(refund) = refund {
		txn = self
			.services
			.pusher
			.stage_refund(txn, counters, refund, redaction_position)
			.await;
	}

	self.services.sticky.unindex(&mut txn, pdu_id);
	self.stage_rewrite(&mut txn, pdu_id, redacted, rewrite);

	txn
}

/// Records an applied redaction on an accepted PDU that does not carry it.
///
/// A database migrated from another homeserver implementation can hold an event
/// whose content a redaction already removed but which lacks `redacted_because`,
/// so it reads as unredacted. When the content already equals its redacted
/// form, the row is rewritten in the form `redact_pdu` leaves, skipping the
/// steps that need the original content. As with `redact_pdu`, the latest of
/// several redactions is the one recorded. Returns whether the row was
/// rewritten.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, reason, rules, _state_lock))]
pub async fn restore_redaction<Pdu: Event + Send + Sync>(
	&self,
	event_id: &EventId,
	reason: &Pdu,
	rules: &RedactionRules,
	_state_lock: &RoomMutexGuard,
) -> Result<bool> {
	let Some(pdu_id) = self.get_pdu_id(event_id).await.optional()? else {
		return Ok(false);
	};

	let pdu = self.get_pdu_json_from_id(&pdu_id).await?;

	if !restorable(&pdu, reason.room_id()) {
		return Ok(false);
	}

	if let Some(recorded) = recorded_redaction(&pdu)
		&& !self
			.redaction_precedes(recorded, reason.event_id())
			.await?
	{
		return Ok(false);
	}

	let because = to_canonical_object(reason.as_pdu()).map(redacted_because)?;
	let Some(pdu) = already_redacted(pdu, rules, because)? else {
		return Ok(false);
	};

	self.replace_redacted_pdu(&pdu_id, &pdu, Rewrite::default())
		.await
		.map(|()| true)
}

/// Whether the redaction a row records comes before `later` in the timeline.
///
/// A missing or malformed record, or a missing timeline position, is kept.
/// Other lookup failures are returned to the caller.
#[implement(super::Service)]
async fn redaction_precedes(
	&self,
	recorded: &CanonicalJsonValue,
	later: &EventId,
) -> Result<bool> {
	let Some(recorded) = recorded_event_id(recorded) else {
		return Ok(false);
	};

	let (recorded, later) = join(self.get_pdu_count(recorded), self.get_pdu_count(later)).await;
	let precedes = recorded
		.optional()?
		.zip(later.optional()?)
		.is_some_and(|(recorded, later)| recorded < later);

	Ok(precedes)
}

/// Decides as [`Service::restore_redaction`] does, writing nothing.
///
/// No lock is taken, so the answer describes the rows as they stand. Each
/// timeline mapping is decoded without trusting it, and the event's row is parsed
/// as a release build of the stored-event decoder parses it, without a debug
/// build's assertion that no further record follows the event's. So a mapping
/// the primitive panics on reads as malformed and a row that decoder fails on as
/// unreadable; only a failed read is an error.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn redaction_restoration<Pdu: Event + Send + Sync>(
	&self,
	event_id: &EventId,
	reason: &Pdu,
	rules: &RedactionRules,
) -> Result<Restoration> {
	let pdu_id = match self.pdu_position(event_id).await? {
		| Position::Absent => return Ok(Restoration::Moot),
		| Position::Damaged => return Ok(Restoration::Malformed),
		| Position::At(pdu_id) => pdu_id,
	};

	let pdu = self
		.db
		.pduid_pdu
		.get(&pdu_id)
		.await
		.optional()?
		.and_then(|pdu| leading_json::<CanonicalJsonObject>(&pdu).ok());

	let Some(pdu) = pdu else {
		return Ok(Restoration::Unreadable);
	};

	if !restorable(&pdu, reason.room_id()) {
		return Ok(Restoration::Moot);
	}

	if let Some(recorded) = recorded_redaction(&pdu) {
		let Some(precedes) = self
			.precedes_checked(recorded, reason.event_id())
			.await?
		else {
			return Ok(Restoration::Malformed);
		};

		if !precedes {
			return Ok(Restoration::Moot);
		}
	}

	let Ok(because) = to_canonical_object(reason.as_pdu()).map(redacted_because) else {
		return Ok(Restoration::Unreadable);
	};

	let restoration = match already_redacted(pdu, rules, because) {
		| Ok(Some(_)) => Restoration::Due,
		| Ok(None) => Restoration::Moot,
		| Err(_) => Restoration::Unreadable,
	};

	Ok(restoration)
}

/// Whether the redaction a row records comes before `later`, as
/// `redaction_precedes` decides it.
///
/// Each timeline mapping is decoded untrusted, and `None` means one does not
/// decode, where that would panic.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn precedes_checked(
	&self,
	recorded: &CanonicalJsonValue,
	later: &EventId,
) -> Result<Option<bool>> {
	let Some(recorded) = recorded_event_id(recorded) else {
		return Ok(Some(false));
	};

	let (recorded, later) = join(self.pdu_position(recorded), self.pdu_position(later)).await;
	let precedes = match (recorded?, later?) {
		| (Position::Damaged, _) | (_, Position::Damaged) => None,
		| (Position::At(recorded), Position::At(later)) =>
			Some(recorded.pdu_count() < later.pdu_count()),
		| _ => Some(false),
	};

	Ok(precedes)
}

fn event_type(pdu: &CanonicalJsonObject) -> Option<TimelineEventType> {
	pdu.get("type")
		.and_then(CanonicalJsonValue::as_str)
		.map(TimelineEventType::from)
}

/// Whether a stored event in the room is of a type a redaction can apply to.
///
/// This server and the implementations it migrates from refuse to redact a
/// create or server ACL event whatever the sender's power, so no such row was
/// redacted.
fn restorable(pdu: &CanonicalJsonObject, room_id: &RoomId) -> bool {
	let in_room = pdu
		.get("room_id")
		.and_then(CanonicalJsonValue::as_str)
		.is_some_and(|id| id == room_id.as_str());

	let redactable = event_type(pdu).is_none_or(|kind| {
		!matches!(kind, TimelineEventType::RoomCreate | TimelineEventType::RoomServerAcl)
	});

	in_room && redactable
}

fn recorded_redaction(pdu: &CanonicalJsonObject) -> Option<&CanonicalJsonValue> {
	pdu.get("unsigned")
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|unsigned| unsigned.get("redacted_because"))
}

fn recorded_event_id(recorded: &CanonicalJsonValue) -> Option<&EventId> {
	recorded
		.as_object()
		.and_then(|recorded| recorded.get("event_id"))
		.and_then(CanonicalJsonValue::as_str)
		.and_then(|id| <&EventId>::try_from(id).ok())
}

/// The redacted form of an event whose content the redaction already removed.
///
/// `None` when redacting would still remove content, so no redaction has been
/// applied to it.
fn already_redacted(
	pdu: CanonicalJsonObject,
	rules: &RedactionRules,
	because: RedactedBecause,
) -> Result<Option<CanonicalJsonObject>> {
	let content = pdu.get("content").cloned();
	let redacted = redact_keeping_thread(pdu, true, rules, because)?;
	let unchanged = redacted.get("content") == content.as_ref();

	Ok(unchanged.then_some(redacted))
}

/// Redacts an event, keeping the unsigned fields private to its sender and, when
/// asked, its thread summary.
///
/// The redaction rewrites `unsigned` wholesale and keeps the private fields in
/// storage. Serving still strips them for anyone but the sender, and gives the
/// sender the transaction ID only on the device recorded as sending it.
fn redact_keeping_thread(
	mut pdu: CanonicalJsonObject,
	keep_thread: bool,
	rules: &RedactionRules,
	because: RedactedBecause,
) -> Result<CanonicalJsonObject> {
	let thread = keep_thread.and_then(|| thread_bundle_mut(&mut pdu).map(take));
	let private = PRIVATE_UNSIGNED.map(|key| unsigned_mut(&mut pdu)?.remove_entry(key));

	redact_in_place(&mut pdu, rules, Some(because))
		.map_err(|err| err!("invalid event: {err}"))?;

	let relations = thread.map(|thread| {
		let relations = [("m.thread".into(), CanonicalJsonValue::Object(thread))].into();

		("m.relations".into(), CanonicalJsonValue::Object(relations))
	});

	if let Some(unsigned) = unsigned_mut(&mut pdu) {
		unsigned.extend(private.into_iter().flatten().chain(relations));
	}

	Ok(pdu)
}

fn unsigned_mut(pdu: &mut CanonicalJsonObject) -> Option<&mut CanonicalJsonObject> {
	pdu.get_mut("unsigned")
		.and_then(CanonicalJsonValue::as_object_mut)
}

/// The redaction as recorded on the event it redacts, without its own `unsigned`.
///
/// That field holds what the server knows about the redaction, such as the
/// sender's transaction id, which is not for the readers of the redacted event.
fn redacted_because(mut reason: CanonicalJsonObject) -> RedactedBecause {
	reason.remove("unsigned");
	RedactedBecause::from_json(reason)
}

#[cfg(test)]
mod tests {
	use ruma::{RoomVersionId, room_id};
	use serde_json::{from_value, json};

	use super::*;

	#[test]
	fn redaction_keeps_the_targets_private_fields_alone() {
		let target = object(json!({
			"type": "m.room.message",
			"content": { "body": "hello", "msgtype": "m.text" },
			"unsigned": {
				"transaction_id": "target-txn",
				"org.matrix.msc4140.delay_id": "syd_target",
				"org.tuwunel.device_id": "TARGETDEV",
				"foreign.reference": "$redaction",
			},
		}));

		let reason = object(json!({
			"type": "m.room.redaction",
			"content": { "redacts": "$target" },
			"unsigned": { "transaction_id": "redactor-txn", "org.tuwunel.device_id": "REDACTORDEV" },
		}));

		let redacted = redact_keeping_thread(target, true, &rules(), redacted_because(reason))
			.expect("redactable event");

		let expected = object(json!({
			"transaction_id": "target-txn",
			"org.matrix.msc4140.delay_id": "syd_target",
			"org.tuwunel.device_id": "TARGETDEV",
			"redacted_because": {
				"type": "m.room.redaction",
				"content": { "redacts": "$target" },
			},
		}));

		assert_eq!(unsigned(&redacted), &expected);
	}

	#[test]
	fn unredacted_content_is_not_an_already_redacted() {
		let target = object(json!({
			"type": "m.room.message",
			"content": { "body": "hello", "msgtype": "m.text" },
		}));

		let applied = already_redacted(target, &rules(), because()).expect("redactable event");

		assert!(applied.is_none());
	}

	#[test]
	fn emptied_content_is_restored_alone_in_unsigned() {
		let target = object(json!({
			"type": "m.room.message",
			"content": {},
			"unsigned": { "foreign.reference": "$redaction" },
		}));

		let redacted = already_redacted(target, &rules(), because())
			.expect("redactable event")
			.expect("redaction already applied");

		let unsigned = unsigned(&redacted);

		assert_eq!(unsigned.len(), 1);
		assert!(unsigned.contains_key("redacted_because"));
	}

	#[test]
	fn kept_content_is_an_already_redacted() {
		let target = object(json!({
			"type": "m.room.member",
			"state_key": "@alice:example.org",
			"content": { "membership": "join" },
		}));

		let applied = already_redacted(target, &rules(), because()).expect("redactable event");

		assert!(applied.is_some());
	}

	#[test]
	fn restored_row_matches_a_native_redaction() {
		let original = object(json!({
			"type": "m.room.message",
			"room_id": "!room:example.org",
			"sender": "@alice:example.org",
			"content": { "body": "hello", "msgtype": "m.text" },
			"unsigned": { "transaction_id": "target-txn" },
		}));

		let imported = object(json!({
			"type": "m.room.message",
			"room_id": "!room:example.org",
			"sender": "@alice:example.org",
			"content": {},
			"unsigned": { "foreign.reference": "$redaction", "transaction_id": "target-txn" },
		}));

		let native =
			redact_keeping_thread(original, true, &rules(), because()).expect("redactable event");

		let restored = already_redacted(imported, &rules(), because())
			.expect("redactable event")
			.expect("redaction already applied");

		assert_eq!(restored, native);
	}

	#[test]
	fn restored_root_keeps_its_thread_summary() {
		let relations =
			json!({ "m.thread": { "count": 2, "latest_event": { "event_id": "$reply" } } });

		let target = object(json!({
			"type": "m.room.message",
			"content": {},
			"unsigned": { "m.relations": relations },
		}));

		let redacted = already_redacted(target, &rules(), because())
			.expect("redactable event")
			.expect("redaction already applied");

		assert_eq!(
			unsigned(&redacted).get("m.relations"),
			Some(&CanonicalJsonValue::Object(object(relations)))
		);
	}

	#[test]
	fn unredactable_or_foreign_room_rows_are_left_alone() {
		let room_id = room_id!("!room:example.org");
		let unrecorded = object(json!({ "room_id": room_id, "content": {} }));
		let create = object(json!({
			"type": "m.room.create",
			"room_id": room_id,
			"content": { "room_version": "11" },
		}));

		let elsewhere = object(json!({ "room_id": "!other:example.org", "content": {} }));

		assert!(restorable(&unrecorded, room_id));
		assert!(!restorable(&create, room_id));
		assert!(!restorable(&elsewhere, room_id));
	}

	#[test]
	fn recorded_redaction_is_found() {
		let unrecorded = object(json!({ "content": {} }));
		let recorded = object(json!({
			"unsigned": { "redacted_because": { "event_id": "$redaction" } },
		}));

		let nameless = object(json!({ "unsigned": { "redacted_because": {} } }));

		assert!(recorded_redaction(&unrecorded).is_none());
		assert!(recorded_redaction(&recorded).is_some());
		assert!(recorded_redaction(&nameless).is_some());
	}

	fn object(value: serde_json::Value) -> CanonicalJsonObject {
		from_value(value).expect("canonical JSON object")
	}

	fn unsigned(pdu: &CanonicalJsonObject) -> &CanonicalJsonObject {
		pdu.get("unsigned")
			.and_then(CanonicalJsonValue::as_object)
			.expect("unsigned object")
	}

	fn rules() -> RedactionRules {
		RoomVersionId::V11
			.rules()
			.expect("known room version")
			.redaction
	}

	fn because() -> RedactedBecause {
		redacted_because(object(json!({
			"type": "m.room.redaction",
			"content": { "redacts": "$target" },
		})))
	}
}
