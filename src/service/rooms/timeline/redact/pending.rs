//! MSC1659: a redaction of an event outside the timeline, applied when the
//! event arrives.
//!
//! Such a redaction leaves a row keyed by its room, its target and itself, also
//! when it is soft-failed because only the target can show that its sender may
//! redact it. The write that places the target reads the rows, applies the
//! first redaction whose sender may redact the target then, and deletes them
//! all. Each redaction is then queued to be weighed again, so a soft-failed one
//! follows its target into the timeline.
//!
//! An event held outside the timeline is served from there, to clients as state
//! and to other servers by its ID, so its copy is redacted as well. If the
//! redaction arrives second, the held copy is redacted at once. If it arrives
//! first, the event is redacted as it is stored.

use std::pin::pin;

use futures::{FutureExt, TryStreamExt, future::try_join};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, RoomId,
	canonical_json::RedactedBecause, room_version_rules::RedactionRules,
};
use tuwunel_core::{
	Result, debug_warn, implement,
	smallvec::SmallVec,
	utils::{BoolExt, IterStream, result::NotFound, stream::TryWidebandExt},
};
use tuwunel_database::{Ignore, Interfix, Json, Txn};
use tuwunel_matrix::{
	event::Event,
	pdu::{PduEvent, storable},
};

use super::{event_type, recorded_event_id, redact_keeping_thread, redactable, redacted_because};

/// A pending row's key: the room, the target and the redaction.
///
/// The room leads, so the room's purge deletes its rows as one prefix.
type Key<'a> = (&'a RoomId, &'a EventId, &'a EventId);

/// The redactions pending for one event; usually one.
type Reasons = SmallVec<[OwnedEventId; 1]>;

/// An arriving event's JSON to place, and the event redacted when a pending
/// redaction applies.
///
/// The JSON is the event's own when none applies, and its redacted form
/// otherwise.
type Applied = (CanonicalJsonObject, Option<Box<Redacted>>);

/// The pending redactions an arriving event meets, read before its write.
///
/// The caller places the event as `redacted` leaves it, when one applies, and
/// stages the arrival in the event's write, which deletes every row read.
pub(crate) struct Arrival {
	/// Every redaction pending for the event, whose rows its write deletes.
	reasons: Reasons,

	/// The event as one of them redacts it, when one applies.
	redacted: Option<Box<Redacted>>, // cold arm
}

/// An arriving event in the redacted form a pending redaction gives it.
///
/// An arrival holds it boxed: few events meet a pending redaction, and the
/// arrival is held across the placement's awaits.
struct Redacted {
	pdu: PduEvent,

	/// The event's original, when it is retained: retention is on, none is
	/// saved yet, and redaction removes some of its content.
	original: Option<CanonicalJsonObject>,
}

/// An event held outside the timeline, as a redaction leaves it.
///
/// It is written at once, since the held copy is what is served for as long as
/// the event has no place in the timeline.
pub(in super::super) struct Held {
	json: CanonicalJsonObject,

	/// The event's original, when it is retained, as [`Redacted`] has it.
	original: Option<CanonicalJsonObject>,
}

/// Reads the redactions pending for an event about to be placed, and returns
/// the event's JSON to place: redacted when one of them applies, else `json`.
///
/// With none pending, the common case, the arrival stages nothing. The first
/// redaction in key order whose sender may redact the event now applies,
/// judged by the federation rule of `user_can_redact` against the room's
/// current state. A failed read of the rows, of a redaction they name, of the
/// room's version or of whether the original is retained fails the placement
/// before anything is written, as does a judgment that errs: the event's write
/// deletes its rows, so a redaction passed over is lost. One that is missing or
/// does not decode is passed over.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn redaction_on_arrival(
	&self,
	pdu: &PduEvent,
	json: CanonicalJsonObject,
) -> Result<(CanonicalJsonObject, Arrival)> {
	let reasons = self
		.pending_reasons(pdu.room_id(), pdu.event_id())
		.await?;

	if reasons.is_empty() {
		return Ok((json, Arrival { reasons, redacted: None }));
	}

	let (json, redacted) = self
		.first_applying(pdu, json, &reasons)
		.boxed() // cold arm
		.await?;

	Ok((json, Arrival { reasons, redacted }))
}

/// An event outside the timeline with its pending redaction applied, for
/// another event that copies its content.
///
/// `None` when none applies. Nothing is written, so the event still meets its
/// pending redactions when it arrives. An arrival passes over a redaction that
/// is missing or does not decode; here that is an error too, so the caller never
/// takes the event for one without any.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(in super::super) async fn redacted_by_pending(
	&self,
	pdu: &PduEvent,
) -> Result<Option<PduEvent>> {
	let reasons = self
		.pending_reasons(pdu.room_id(), pdu.event_id())
		.await?;

	if reasons.is_empty() {
		return Ok(None);
	}

	self.first_redacted_form(pdu, &reasons)
		.boxed() // cold arm
		.await
}

#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn pending_reasons(&self, room_id: &RoomId, event_id: &EventId) -> Result<Reasons> {
	let prefix = (room_id, event_id, Interfix);

	let reasons = self
		.db
		.pendingredactions
		.keys_prefix(&prefix)
		.map_ok(|(_, _, reason): (Ignore, Ignore, &EventId)| reason.to_owned())
		.try_collect()
		.await;

	#[cfg(test)]
	let reasons = self.pending_rows.read_io(reasons);

	reasons
}

/// The event as the first of `reasons` that applies redacts it.
///
/// Every redaction is read before any is judged, so a failed read aborts the
/// copy. So does a redaction the event does not take.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn first_redacted_form(
	&self,
	pdu: &PduEvent,
	reasons: &[OwnedEventId],
) -> Result<Option<PduEvent>> {
	let reasons: Vec<_> = reasons
		.iter()
		.try_stream()
		.wide_and_then(|reason| self.get_pdu(reason))
		.try_collect()
		.await?;

	let applying = reasons
		.into_iter()
		.try_stream()
		.try_filter_map(|reason| self.applying(pdu, reason));

	let Some(reason) = pin!(applying).try_next().await? else {
		return Ok(None);
	};

	let rules = self
		.services
		.state
		.get_room_version_rules(pdu.room_id())
		.await?;

	let because = redacted_because(reason.to_canonical_object());
	let (redacted, _) =
		redacted_event(pdu, pdu.to_canonical_object(), &rules.redaction, because)?;

	Ok(Some(redacted))
}

/// Returns the arriving event's JSON and the event redacted, by the redaction
/// its held copy records or the first applicable one of `reasons`.
///
/// A recorded redaction is not judged again: its sender may have lost the power
/// since, and no later copy undoes it. Its row is among `reasons`, as only the
/// event's placement deletes that. `json` comes back itself when none applies.
#[implement(super::super::Service)]
async fn first_applying(
	&self,
	pdu: &PduEvent,
	json: CanonicalJsonObject,
	reasons: &[OwnedEventId],
) -> Result<Applied> {
	if let Some(reason) = self.held_redaction(pdu.event_id()).await? {
		return self.redacted_form(pdu, json, &reason).await;
	}

	let valid = reasons
		.iter()
		.try_stream()
		.try_filter_map(|reason| self.valid_reason(pdu, reason));

	match pin!(valid).try_next().await? {
		| Some(reason) => self.redacted_form(pdu, json, &reason).await,
		| None => Ok((json, None)),
	}
}

/// The redaction that the copy of an event held outside the timeline records.
///
/// `None` when no copy is held, or it is whole or does not decode. A transient
/// storage fault is an error, so a redacted copy never reads as whole.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn held_redaction(&self, event_id: &EventId) -> Result<Option<PduEvent>> {
	let copy = self.get_outlier_pdu_json(event_id).await;

	#[cfg(test)]
	let copy = self.held_copy.read_io(copy);

	let copy = match copy {
		| Err(error) if error.is_transient_io() => return Err(error),
		| copy => copy.ok(),
	};

	let reason = copy.and_then(|copy| {
		let recorded = into_recorded(copy)?;
		let id = recorded_event_id(&recorded)?.to_owned();
		let CanonicalJsonValue::Object(because) = recorded else {
			return None;
		};

		PduEvent::from_object_and_eventid(&id, because).ok()
	});

	Ok(reason)
}

fn into_recorded(copy: CanonicalJsonObject) -> Option<CanonicalJsonValue> {
	let field = |object: CanonicalJsonObject, name: &str| {
		object
			.into_iter()
			.find_map(|(key, value)| (key == name).then_some(value))
	};

	match field(copy, "unsigned")? {
		| CanonicalJsonValue::Object(unsigned) => field(unsigned, "redacted_because"),
		| _ => None,
	}
}

/// The pending redaction `id`, when its sender may redact `target` now.
///
/// A redaction that is missing or does not decode is passed over, as it never
/// applies. One a passing storage fault hides is an error.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn valid_reason(&self, target: &PduEvent, id: &EventId) -> Result<Option<PduEvent>> {
	let reason = self.get_pdu(id).await;

	#[cfg(test)]
	let reason = self.pending_reason.read_io(reason);

	match reason {
		| Ok(reason) => self.applying(target, reason).await,
		| Err(error) if error.is_transient_io() => Err(error),
		| Err(error) => {
			debug_warn!(%id, %error, "Unreadable pending redaction");

			Ok(None)
		},
	}
}

/// The pending redaction `reason` itself, when its sender may redact `target`
/// now.
///
/// The federation rule judges it, against the room's current state.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn applying(&self, target: &PduEvent, reason: PduEvent) -> Result<Option<PduEvent>> {
	let applies = self
		.services
		.state_accessor
		.may_redact(Some(target), reason.sender(), target.room_id(), true)
		.await?;

	Ok(applies.then_some(reason))
}

/// The redacted form of a held event a backfilled redaction names, when the
/// redaction's sender may redact it now.
///
/// Backfill places a redaction without judging its sender, so the sender is
/// judged here. A refusal leaves the copy whole, and placement checks again. A
/// transient storage fault over the copy is an error, so it never reads as
/// absent and the redaction is offered again.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(in super::super) async fn redacted_held(
	&self,
	target: &EventId,
	reason: &PduEvent,
) -> Result<Option<Held>> {
	let held = self.get_pdu(target).await;

	#[cfg(test)]
	let held = self.held_copy.read_io(held);

	let held = match held {
		| Err(error) if error.is_transient_io() => return Err(error),
		| held => held.ok(),
	};

	let allowed = self
		.services
		.state_accessor
		.may_redact(held.as_ref(), reason.sender(), reason.room_id(), true)
		.await?;

	allowed
		.then_async(|| self.redacted_outlier(target, reason))
		.await
		.transpose()
		.map(Option::flatten)
}

/// The redacted form of an event held outside the timeline, as `reason` redacts
/// it.
///
/// `None` when none is held, or the held copy does not take the redaction. A
/// copy that does not parse as an event, such as stripped state an earlier
/// release stored, is served to nobody and passed over. The copy's room and type
/// are checked here as well, since it can arrive after the redaction's sender
/// was judged without it. A sticky event withheld from the timeline is redacted
/// too, since the redaction's marker already refuses its promotion.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn redacted_outlier(
	&self,
	target: &EventId,
	reason: &PduEvent,
) -> Result<Option<Held>> {
	let copy = self
		.get_outlier_pdu_json(target)
		.await
		.present()?
		.filter(|json| redactable_held(json, reason.room_id()))
		.and_then(|json| {
			PduEvent::from_object_and_eventid(target, json.clone())
				.ok()
				.map(|pdu| (json, pdu))
		});

	let Some((json, pdu)) = copy else {
		return Ok(None);
	};

	let (json, redacted) = self.redacted_form(&pdu, json, reason).await?;
	let held = redacted.map(|redacted| Held { json, original: redacted.original });

	Ok(held)
}

/// Stores a received event outside the timeline after applying any redaction
/// pending for it.
///
/// A peer can send an event again whole after its held copy was redacted, so
/// each copy is judged as it is stored. The pending rows stay for the event's
/// placement, which redacts it as well.
///
/// # Errors
///
/// A failed read of the pending rows, or of whether one applies, stores nothing.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(in super::super) async fn store_held(
	&self,
	event_id: &EventId,
	json: &CanonicalJsonObject,
) -> Result {
	let room_id = json
		.get("room_id")
		.and_then(CanonicalJsonValue::as_str)
		.and_then(|room_id| <&RoomId>::try_from(room_id).ok())
		.filter(|room_id| redactable_held(json, room_id));

	let reasons = match room_id {
		| Some(room_id) => self.pending_reasons(room_id, event_id).await?,
		| None => Reasons::new(),
	};

	if reasons.is_empty() {
		self.add_pdu_outlier(event_id, json);
		return Ok(());
	}

	self.store_redacted(event_id, json, &reasons)
		.boxed() // cold arm
		.await
}

/// Stores a received event outside the timeline after applying the redaction its
/// held copy records, or else the first applicable one in `reasons`.
///
/// One write carries the redacted copy and, when retention keeps it, the
/// original. The event is stored whole when none applies or it does not parse.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn store_redacted(
	&self,
	event_id: &EventId,
	json: &CanonicalJsonObject,
	reasons: &[OwnedEventId],
) -> Result {
	let Ok(pdu) = PduEvent::from_object_and_eventid(event_id, json.clone()) else {
		self.add_pdu_outlier(event_id, json);
		return Ok(());
	};

	let (json, redacted) = self
		.first_applying(&pdu, json.clone(), reasons)
		.await?;

	let original = redacted.and_then(|redacted| redacted.original);

	self.stage_held(self.db.db.txn(), event_id, &Held { json, original })
		.execute();

	Ok(())
}

/// The arriving event's JSON as `reason` redacts it, and the event redacted.
///
/// Its original is retained only when redaction removes content, since a peer
/// may serve an event already redacted. An event that does not take the
/// redaction keeps its JSON and is not redacted.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn redacted_form(
	&self,
	pdu: &PduEvent,
	json: CanonicalJsonObject,
	reason: &PduEvent,
) -> Result<Applied> {
	let (room_id, event_id) = (pdu.room_id(), pdu.event_id());
	let rules = self
		.services
		.state
		.get_room_version_rules(room_id);

	let retains = self.services.retention.retains(event_id);
	let (rules, retains) = try_join(rules, retains).await?;

	let because = redacted_because(reason.to_canonical_object());
	let redacted = redacted_event(pdu, json.clone(), &rules.redaction, because)
		.inspect_err(|error| debug_warn!(%event_id, %error, "Redaction not taken"));

	let Ok((pdu, redacted)) = redacted else {
		return Ok((json, None));
	};

	let retain = retains && redacted.get("content") != json.get("content");
	let original = retain.then_some(json);

	Ok((redacted, Some(Box::new(Redacted { pdu, original }))))
}

/// Redacts an arriving event's JSON, and parses the event from it.
///
/// Room versions before 11 strip a redaction's top-level `redacts`. The parsed
/// event keeps the original's, so a redaction placed already redacted still
/// acts on its own target, as one redacted after its placement already has.
pub(super) fn redacted_event(
	pdu: &PduEvent,
	json: CanonicalJsonObject,
	rules: &RedactionRules,
	because: RedactedBecause,
) -> Result<(PduEvent, CanonicalJsonObject)> {
	// An arriving event carries no thread summary of its own.
	let keep_thread = true;
	let redacted = redact_keeping_thread(json, keep_thread, rules, because)?;
	let event = PduEvent::from_object_and_eventid(pdu.event_id(), redacted.clone())?;
	let event = PduEvent { redacts: pdu.redacts.clone(), ..event };

	Ok((event, redacted))
}

/// Whether an event held outside the timeline takes a redaction there.
///
/// A held redaction keeps its own content. It may be waiting for the event it
/// names, and a redacted copy no longer matches its hash, so the pipeline would
/// refuse it when that event arrives.
fn redactable_held(json: &CanonicalJsonObject, room_id: &RoomId) -> bool {
	redactable(json, room_id) && event_type(json) != Some("m.room.redaction")
}

impl Arrival {
	/// The arriving event as a pending redaction redacts it.
	///
	/// `None` when none is pending, or none of them applies: the event is
	/// placed as it arrived.
	#[inline]
	pub(crate) fn redacted(&self) -> Option<&PduEvent> {
		self.redacted
			.as_ref()
			.map(|redacted| &redacted.pdu)
	}
}

/// Stages, in the arriving event's write, the deletion of every pending row it
/// met, and the original when retention keeps it.
///
/// A row whose redaction did not apply goes too: the redaction is weighed once
/// both events are present.
#[implement(super::super::Service)]
pub(in super::super) fn stage_arrival(
	&self,
	mut txn: Txn,
	Arrival { reasons, redacted }: &Arrival,
	pdu: &PduEvent,
) -> Txn {
	let (room_id, event_id) = (pdu.room_id(), pdu.event_id());

	let original = redacted
		.as_ref()
		.and_then(|redacted| redacted.original.as_ref());

	self.stage_retained(&mut txn, event_id, original);

	for reason in reasons {
		let key: Key<'_> = (room_id, event_id, reason);

		txn.del(&self.db.pendingredactions, key);
	}

	txn
}

/// Queues the redactions an arrived event met, to be weighed again now that it
/// is placed.
///
/// The caller committed the event's write. Any of them still soft-failed is then
/// appended if its sender may redact the event.
#[implement(super::super::Service)]
pub(in super::super) fn release_pending(&self, room_id: &RoomId, arrival: &Arrival) {
	for reason in &arrival.reasons {
		self.services
			.event_handler
			.release(room_id, reason);
	}
}

/// Stages the redacted copy of an event held outside the timeline, and the
/// original when retention keeps it.
///
/// One write carries both, so the original is never lost to a redaction that
/// commits without it.
#[implement(super::super::Service)]
pub(in super::super) fn stage_held(
	&self,
	mut txn: Txn,
	target: &EventId,
	Held { json, original }: &Held,
) -> Txn {
	self.stage_retained(&mut txn, target, original.as_ref());
	txn.raw_put(&self.db.eventid_outlierpdu, target, Json(storable(json)));

	txn
}

#[implement(super::super::Service)]
fn stage_retained(
	&self,
	txn: &mut Txn,
	event_id: &EventId,
	original: Option<&CanonicalJsonObject>,
) {
	if let Some(original) = original {
		self.services
			.retention
			.stage_original(txn, event_id, original);
	}
}

/// Stages, in a redaction's write or its soft-failed verdict's, the pending row
/// of its target outside the timeline.
///
/// The write that places the target weighs the redaction again and deletes the
/// row; a room purge deletes it too.
#[implement(super::super::Service)]
pub(crate) fn stage_pending(
	&self,
	mut txn: Txn,
	room_id: &RoomId,
	target: &EventId,
	reason: &EventId,
) -> Txn {
	let key: Key<'_> = (room_id, target, reason);

	txn.put_raw(&self.db.pendingredactions, key, []);
	txn
}

/// Deletes a room's pending rows, as the room is purged.
///
/// The rows share the room's key prefix, so every one goes whatever its target.
#[implement(super::super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn delete_pending_redactions(&self, room_id: &RoomId) {
	self.db
		.pendingredactions
		.del_prefix(&(room_id, Interfix))
		.await;
}
