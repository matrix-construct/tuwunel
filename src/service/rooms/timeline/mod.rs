//! Stores accepted room events, outliers, and their timeline indexes.
//!
//! The service maps event IDs to per-room stream positions, presents events to
//! users, and coordinates append, backfill, purge, and redaction operations.
//! Timeline insertion is serialized by the innermost per-room lock.

mod append;
mod backfill;
mod build;
mod checked;
mod create;
mod pdus;
mod prev_content;
mod purge;
mod redact;
mod related;

#[cfg(test)]
mod tests;

use std::{borrow::Cow, fmt::Write, sync::Arc};

use async_trait::async_trait;
use futures::{
	FutureExt, StreamExt, TryFutureExt, TryStreamExt,
	future::{Either, select, select_ok, try_join},
	pin_mut,
};
use ruma::{
	CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, RoomId,
	UserId, api::Direction, events::room::encrypted::Relation, signatures::Verified,
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Error, Result, at, err, implement,
	smallvec::SmallVec,
	trace,
	utils::{
		MutexMap, MutexMapGuard,
		future::TryExtExt,
		result::{LogErr, NotFound},
		stream::{IterStream, TryReadyExt},
	},
	warn,
};
use tuwunel_database::{Database, Deserialized, Json, Map, Txn};
/// Re-exports the typed and raw persistent timeline identifiers.
///
/// Both forms encode a room-local stream position suitable for database keys.
pub use tuwunel_matrix::pdu::{PduId, RawPduId};
use tuwunel_matrix::{
	ShortEventId,
	pdu::{PduCount, PduEvent, storable},
	room::state::resolution::FetchEvent,
};

/// Re-exports the standard timeline item and count-key transformation.
///
/// Timeline consumers use these alongside the service's directional streams.
pub use self::pdus::{PdusIterItem, bias_count};
pub(crate) use self::{
	append::{Incoming, IncomingState, JoinState},
	checked::{Mapped, Position},
	redact::Restoration,
};
pub use self::{
	backfill::Backfilled,
	build::{Collision, Local, Message},
};
use crate::rooms::{
	obligations::Staging,
	short::{ShortRoomId, ShortStateHash},
	threads::RedactedRoot,
};
#[cfg(test)]
use crate::test_utils::Fault;

/// Provides persistent event lookup, insertion, and room timeline traversal.
///
/// Accepted events and outliers occupy separate maps while event IDs point to
/// accepted timeline positions. A per-room insertion lock serializes the final
/// mutation stage after federation and state work.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	db: Data,
	/// Serializes client message sends in a room as the outermost per-room
	/// operation.
	///
	/// Only the client send route takes it, through `lock_send`, before the
	/// state mutex. Never acquire it while holding any other mutex for the same
	/// room.
	mutex_send: RoomMutexMap,

	/// Serializes timeline insertion as the leaf per-room operation.
	///
	/// Acquire it after any federation, state or event mutex held for the same
	/// room. Never acquire an outer mutex while holding this guard. Room
	/// deletion takes it after its obligations sweep and holds it until the
	/// room's short id is deleted, so a backfill, which holds no state mutex,
	/// rechecks the short id under it before placing an event. An append reads
	/// its relations under it, and a history purge deletes each event's row
	/// under it, so neither a backfill nor a purge changes an event the append
	/// read before the append's write commits.
	pub mutex_insert: RoomMutexMap,

	/// Serializes the evaluation of one event, whichever path it arrives by.
	///
	/// Acquire it after any federation or state mutex held for the event's
	/// room and before the insertion mutex, and never wait for the state mutex
	/// while holding it; a placing path takes it through `lock_event`. The map
	/// holds one entry per event held or waited for: by an evaluation, which
	/// also holds its room's federation or state mutex, by a history purge's
	/// current event, or by an obligation's runner or room deletion sweep.
	/// Scheduling a federation record holds it, with the room's state mutex,
	/// through the record's commit. An adoption takes the room's state mutex
	/// before its root's event mutex and holds both through its commit.
	pub mutex_event: EventMutexMap,

	/// Fails a redaction's read of its target's PDU ID.
	#[cfg(test)]
	pub(crate) redaction_target: Fault,

	/// Interrupts a backfilled redaction's read of the room's power levels.
	#[cfg(test)]
	pub(crate) power_levels: Fault,

	/// Interrupts a redaction's read of its target's row before its write.
	#[cfg(test)]
	pub(crate) target_row: Fault,

	/// Interrupts a redaction's read of its target's row through its write.
	#[cfg(test)]
	pub(crate) staged_target_row: Fault,

	/// Interrupts the scan of the redactions pending for an event.
	#[cfg(test)]
	pub(crate) pending_rows: Fault,

	/// Interrupts the read of the copy of an event held outside the timeline.
	#[cfg(test)]
	pub(crate) held_copy: Fault,

	/// Interrupts an arriving event's read of a redaction pending for it.
	#[cfg(test)]
	pub(crate) pending_reason: Fault,

	/// Fails the decisive read of whether an event is already accepted.
	#[cfg(test)]
	pub(crate) event_mapping: Fault,

	/// Fails backfill's read of an event's placement under its write guards.
	#[cfg(test)]
	pub(crate) backfill_placement: Fault,

	/// Fails backfill's read of a room's short id under its write guards.
	#[cfg(test)]
	pub(crate) backfill_generation: Fault,
}

struct Data {
	eventid_outlierpdu: Arc<Map>,
	eventid_pduid: Arc<Map>,
	pduid_pdu: Arc<Map>,
	pendingredactions: Arc<Map>,
	roomid_tscount_pducount: Arc<Map>,
	db: Arc<Database>,
}

/// What a redacted event's rewrite writes beside the event's row, in its batch.
///
/// Startup repair passes the default, rewriting the event's row alone.
#[derive(Default)]
pub(super) struct Rewrite<'a, 'b> {
	/// The thread root whose summary drops the redacted reply.
	pub(super) root: Option<RedactedRoot>,

	/// The text the event was indexed by before its redaction, whose search
	/// rows go.
	pub(super) indexed: Option<&'a str>,

	/// Stages the record adopting the replies the event now roots.
	pub(super) adoption: Option<&'a mut Staging<'b>>,
}

/// Extracts the relation carried by event content.
///
/// Shared by timeline appends and thread summary maintenance.
#[derive(Deserialize)]
pub(crate) struct ExtractRelatesTo {
	#[serde(rename = "m.relates_to")]
	/// The event's typed relation.
	pub(crate) relates_to: Relation,
}

#[derive(Clone, Debug, Deserialize)]
struct ExtractEventId {
	event_id: OwnedEventId,
}

/// A message's `body`.
///
/// A missing or null `body` is none. The event is already stored when this is
/// read, so a message without a text body is passed over, never refused.
#[derive(Deserialize)]
struct MessageBody<'a> {
	#[serde(borrow)]
	body: Option<BorrowedText<'a>>,
}

/// A JSON string, borrowed from its input unless it holds an escape.
///
/// Serde borrows a `Cow` only for a field typed `Cow` itself, not one inside
/// an `Option`, so the `Option` wraps this struct instead.
#[derive(Deserialize)]
struct BorrowedText<'a>(#[serde(borrow)] Cow<'a, str>);

type RoomMutexMap = MutexMap<OwnedRoomId, ()>;
/// Guard proving exclusive access to a room's timeline insertion path.
///
/// Acquire it after any federation, state or event guard held for the same
/// room, and never acquire an outer guard while retaining it.
pub type RoomMutexGuard = MutexMapGuard<OwnedRoomId, ()>;
type EventMutexMap = MutexMap<OwnedEventId, ()>;

/// Guard proving one event's evaluation is exclusive.
///
/// A holder that also needs the room's state lock acquires it before this
/// guard.
pub(crate) type EventMutexGuard = MutexMapGuard<OwnedEventId, ()>;

/// The evaluation guards one holder takes together, usually one event's.
///
/// A redaction's append holds its own and its target's together, so the
/// target stays locked from the redaction's placement check through the
/// rewrite of the target.
pub(crate) type EventGuards = SmallVec<[EventMutexGuard; 1]>;

/// Proof that a client message send holds its room's send order.
///
/// Only `lock_send` makes one, so a state guard cannot stand in for it.
pub struct SendGuard {
	_guard: RoomMutexGuard,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			db: Data {
				eventid_outlierpdu: args.db["eventid_outlierpdu"].clone(),
				eventid_pduid: args.db["eventid_pduid"].clone(),
				pduid_pdu: args.db["pduid_pdu"].clone(),
				pendingredactions: args.db["pendingredactions"].clone(),
				roomid_tscount_pducount: args.db["roomid_tscount_pducount"].clone(),
				db: args.db.clone(),
			},
			mutex_send: RoomMutexMap::new(),
			mutex_insert: RoomMutexMap::new(),
			mutex_event: EventMutexMap::new(),
			#[cfg(test)]
			redaction_target: Fault::default(),
			#[cfg(test)]
			power_levels: Fault::default(),
			#[cfg(test)]
			target_row: Fault::default(),
			#[cfg(test)]
			staged_target_row: Fault::default(),
			#[cfg(test)]
			pending_reason: Fault::default(),
			#[cfg(test)]
			pending_rows: Fault::default(),
			#[cfg(test)]
			held_copy: Fault::default(),
			#[cfg(test)]
			event_mapping: Fault::default(),
			#[cfg(test)]
			backfill_placement: Fault::default(),
			#[cfg(test)]
			backfill_generation: Fault::default(),
		}))
	}

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let mutex_send = self.mutex_send.len();

		writeln!(out, "- send_mutex: {mutex_send}")?;

		let mutex_insert = self.mutex_insert.len();
		writeln!(out, "- insert_mutex: {mutex_insert}")?;

		let mutex_event = self.mutex_event.len();

		writeln!(out, "- event_mutex: {mutex_event}")?;

		Ok(())
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Takes a room's send order for one client message send.
///
/// Take it before the room's state guard and keep it for the whole request, so
/// sends in the room find each other's transactions and keep their arrival
/// order while the state guard is released for a policy server.
#[implement(Service)]
pub async fn lock_send(&self, room_id: &RoomId) -> SendGuard {
	SendGuard {
		_guard: self.mutex_send.lock(room_id).await,
	}
}

/// Takes an event's evaluation guard for a path that must place the event
/// itself.
///
/// A placement another holder made first, normal or backfilled, is refused as
/// a conflict before the caller writes anything.
#[implement(Service)]
pub async fn claim_event(&self, event_id: &EventId) -> Result<EventMutexGuard> {
	let (guard, placed) = self.lock_event(event_id).await?;

	if placed.is_some() {
		return Err!(Conflict("The event is already in the room."));
	}

	Ok(guard)
}

/// Takes an event's evaluation guard, then reads whether the event is already
/// in the timeline.
///
/// The read runs under the guard, so it sees a placement, normal or
/// backfilled, that another holder made first. A missing row reads as no
/// placement; any other read error is returned.
#[implement(Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%event_id,
	),
)]
pub async fn lock_event(
	&self,
	event_id: &EventId,
) -> Result<(EventMutexGuard, Option<RawPduId>)> {
	let guard = self.mutex_event.lock(event_id).await;
	let placed = self.get_pdu_id(event_id).await.present()?;

	Ok((guard, placed))
}

/// Takes an event's evaluation guard with that of the event it redacts, if
/// any, then reads whether the event is already in the timeline.
///
/// Every holder of two event guards takes them in key order, so none deadlock.
/// The redaction's effects read, rewrite and deindex its target under the
/// target's guard, so the search runner, which takes that guard too, cannot
/// index the target in between.
#[implement(Service)]
#[tracing::instrument(
	level = "trace",
	skip_all,
	fields(
		%event_id,
	),
)]
pub async fn lock_event_and_target(
	&self,
	event_id: &EventId,
	redacts: Option<&EventId>,
) -> Result<(EventGuards, Option<RawPduId>)> {
	let guards = match redacts {
		| None => [self.mutex_event.lock(event_id).await].into(),
		| Some(target) =>
			self.mutex_event
				.lock_all([event_id, target].map(ToOwned::to_owned))
				.await,
	};

	let placed = self.get_pdu_id(event_id).await;

	#[cfg(test)]
	let placed = self.event_mapping.read(placed);

	Ok((guards, placed.present()?))
}

/// Replaces the stored JSON of an accepted PDU without changing its ID.
///
/// A definite missing-row result is returned as `NotFound`; otherwise the
/// accepted timeline row is overwritten in place.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn replace_pdu(&self, pdu_id: &RawPduId, pdu_json: &CanonicalJsonObject) -> Result {
	self.require_pdu(pdu_id).await?;

	self.db
		.pduid_pdu
		.raw_put(pdu_id, Json(storable(pdu_json)));

	Ok(())
}

/// Replaces a redacted event, writing what `rewrite` names in the same batch.
///
/// The caller retains the room guard through this write. The batch holds the
/// thread root's index changes, the deletes of the search rows of the text the
/// event was indexed by, and the record adopting the replies the event now
/// roots, so that record commits only if the rewrite does.
#[implement(Service)]
#[tracing::instrument(skip(self, pdu, root, indexed, adoption), level = "debug")]
pub(super) async fn replace_redacted_pdu(
	&self,
	pdu_id: &RawPduId,
	pdu: &CanonicalJsonObject,
	Rewrite { root, indexed, adoption }: Rewrite<'_, '_>,
) -> Result {
	self.require_pdu(pdu_id).await?;
	self.redaction_txn(pdu_id, pdu, Rewrite { root, indexed, adoption })
		.execute();

	Ok(())
}

/// Builds the write of a redacted event's rewrite.
#[implement(Service)]
fn redaction_txn(
	&self,
	pdu_id: &RawPduId,
	pdu: &CanonicalJsonObject,
	rewrite: Rewrite<'_, '_>,
) -> Txn {
	let mut txn = self.db.db.txn();

	self.stage_rewrite(&mut txn, pdu_id, pdu, rewrite);
	txn
}

/// Stages a redacted event after its thread root.
///
/// The redacted row comes last so it wins when a reply names itself as its root.
#[implement(Service)]
pub(super) fn stage_rewrite(
	&self,
	txn: &mut Txn,
	pdu_id: &RawPduId,
	pdu: &CanonicalJsonObject,
	Rewrite { root, indexed, adoption }: Rewrite<'_, '_>,
) {
	if let Some(root) = &root {
		self.services
			.threads
			.stage_redacted_root(txn, root);
	}

	if let Some(indexed) = indexed {
		self.services
			.search
			.stage_deindex(txn, pdu_id, indexed);
	}

	if let Some(staging) = adoption {
		staging.stage_adoption(txn, pdu_id);
	}

	self.stage_json(txn, pdu_id, pdu);
}

#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn require_pdu(&self, pdu_id: &RawPduId) -> Result {
	if self.db.pduid_pdu.get(pdu_id).await.is_not_found() {
		return Err!(Request(NotFound("PDU does not exist.")));
	}

	Ok(())
}

/// Stages the JSON of an accepted PDU, new or replaced.
///
/// The caller retains the room's guard until the transaction commits.
#[implement(Service)]
pub(super) fn stage_json(
	&self,
	txn: &mut Txn,
	pdu_id: &RawPduId,
	pdu_json: &CanonicalJsonObject,
) {
	txn.raw_put(&self.db.pduid_pdu, pdu_id, Json(storable(pdu_json)));
}

/// Stores a verified federation event as an outlier unless this server's copy
/// takes precedence.
///
/// An accepted event keeps its copy, and so does any stored event whose new
/// copy had to be redacted. A copy whose content matches its hash replaces an
/// outlier, such as one stored from knock state without a hash check. A
/// pending redaction applies to the stored copy. If that check fails, the join
/// goes on, and the incoming copy is stored only when the held copy is known to
/// be whole or absent.
#[implement(Service)]
#[tracing::instrument(skip(self, pdu), level = "debug")]
pub async fn add_verified_outlier(
	&self,
	event_id: &EventId,
	pdu: &CanonicalJsonObject,
	verified: &Verified,
) {
	let kept = match verified {
		| Verified::All =>
			self.non_outlier_pdu_exists(event_id)
				.is_ok()
				.await,
		| Verified::Signatures => self.pdu_exists(event_id).await,
	};

	if kept {
		return;
	}

	if let Err(error) = self.store_held(event_id, pdu).await {
		warn!(%event_id, %error, "Pending redaction not applied to a held event");

		if self
			.held_redaction(event_id)
			.await
			.is_ok_and(|held| held.is_none())
		{
			self.add_pdu_outlier(event_id, pdu);
		}
	}
}

/// Stores a federation event as an outlier unless the timeline already holds
/// it.
///
/// The lookup and the write run under the event's evaluation guard, released
/// on return, so a copy another path accepted first gains no outlier row after
/// its promotion deleted the last one. A redaction pending for the event is
/// applied to the stored copy. A failed lookup writes nothing.
#[implement(Service)]
pub async fn add_outlier_unless_accepted(
	&self,
	event_id: &EventId,
	pdu: &CanonicalJsonObject,
) -> Result {
	let (_event, placed) = self.lock_event(event_id).await?;

	if placed.is_none() {
		self.store_held(event_id, pdu).await?;
		trace!("Added pdu as outlier.");
	}

	Ok(())
}

/// Stores an event as an outlier outside the accepted room timeline.
///
/// The event is keyed directly by event ID and no accepted-timeline mapping or
/// stream position is created.
#[implement(Service)]
#[tracing::instrument(skip(self, pdu), level = "debug")]
pub fn add_pdu_outlier(&self, event_id: &EventId, pdu: &CanonicalJsonObject) {
	self.db
		.eventid_outlierpdu
		.raw_put(event_id, Json(pdu));
}

/// Returns the earliest accepted PDU in a room, backfilled ones included.
///
/// Unknown or empty rooms report the underlying stream's not-found result.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn first_pdu_in_room(&self, room_id: &RoomId) -> Result<PduEvent> {
	self.first_item_in_room(room_id).await.map(at!(1))
}

/// Returns the earliest PDU in a room's normal timeline.
///
/// Backfilled PDUs sort before it but are skipped, because backfill admits
/// events with whatever timestamp their origin claims. Rooms without a normal
/// PDU report not found.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn first_normal_pdu_in_room(&self, room_id: &RoomId) -> Result<PduEvent> {
	self.first_item_after(room_id, Some(PduCount::Normal(0)))
		.map_ok(at!(1))
		.await
}

/// Returns the latest accepted PDU in a room.
///
/// Presentation removes sender-only transaction metadata because no requesting
/// user is supplied.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn latest_pdu_in_room(&self, room_id: &RoomId) -> Result<PduEvent> {
	let pdus = self.pdus_rev(None, room_id, None).map_ok(at!(1));

	pin_mut!(pdus);
	pdus.try_next()
		.await?
		.ok_or_else(|| err!(Request(NotFound("No PDU's found in room"))))
}

/// Returns the earliest accepted PDU and its room-local stream count.
///
/// The forward room stream provides the first available item after applying
/// ordinary presentation transformations.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn first_item_in_room(&self, room_id: &RoomId) -> Result<(PduCount, PduEvent)> {
	self.first_item_after(room_id, None).await
}

/// Returns the first accepted PDU after an exclusive `from` count.
///
/// Without a count the room's backfilled PDUs come first.
#[implement(Service)]
async fn first_item_after(
	&self,
	room_id: &RoomId,
	from: Option<PduCount>,
) -> Result<(PduCount, PduEvent)> {
	let pdus = self.pdus(None, room_id, from);

	pin_mut!(pdus);
	pdus.try_next()
		.await?
		.ok_or_else(|| err!(Request(NotFound("No PDU found in room"))))
}

/// Returns the state snapshot at the room event directly before a count.
///
/// The `before` boundary is exclusive and need not identify an existing event
/// or even belong to the room.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn prev_shortstatehash(
	&self,
	room_id: &RoomId,
	before: PduCount,
) -> Result<ShortStateHash> {
	let shortroomid: ShortRoomId = self
		.services
		.short
		.get_shortroomid(room_id)
		.await
		.map_err(|e| err!(Request(NotFound("Room {room_id:?} not found: {e:?}"))))?;

	let before = PduId { shortroomid, count: before };

	let prev = PduId {
		shortroomid,
		count: self.prev_timeline_count(&before).await?,
	};

	let shorteventid = self.get_shorteventid_from_pdu_id(&prev).await?;

	self.services
		.state
		.get_shortstatehash(shorteventid)
		.await
}

/// Returns the state snapshot at the room event directly after a count.
///
/// The `after` boundary is exclusive and need not identify an existing event
/// or even belong to the room.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn next_shortstatehash(
	&self,
	room_id: &RoomId,
	after: PduCount,
) -> Result<ShortStateHash> {
	let shortroomid = self.shortroomid(room_id).await?;
	let after = PduId { shortroomid, count: after };

	let next = PduId {
		shortroomid,
		count: self.next_timeline_count(&after).await?,
	};

	let shorteventid = self.get_shorteventid_from_pdu_id(&next).await?;

	self.services
		.state
		.get_shortstatehash(shorteventid)
		.await
}

/// Resolves a room's short ID.
///
/// An unknown room is reported as not found rather than as a storage error.
#[implement(Service)]
async fn shortroomid(&self, room_id: &RoomId) -> Result<ShortRoomId> {
	self.services
		.short
		.get_shortroomid(room_id)
		.map_err(|e| err!(Request(NotFound("Room {room_id:?} not found: {e:?}"))))
		.await
}

/// Returns the snapshot preceding the first room event after a count.
///
/// An event at the count is treated as already received, because a client's
/// sync position is often the count of the newest event it received, and need
/// not belong to this room. Current state stands in when no event follows, and
/// a count before the room's first recorded snapshot is not found. A remote
/// event's snapshot precedes it in the event graph rather than in this
/// timeline, so the boundary suits a client's position, not a point in the
/// room's own history.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn shortstatehash_after(
	&self,
	room_id: &RoomId,
	count: PduCount,
) -> Result<ShortStateHash> {
	let shortroomid = self.shortroomid(room_id).await?;
	let after = PduId { shortroomid, count };
	let count = match self.next_timeline_count(&after).await {
		| Ok(count) => count,
		| Err(e) if !e.is_not_found() => return Err(e),
		| Err(_) => {
			return self
				.services
				.state
				.get_room_shortstatehash(room_id)
				.await;
		},
	};

	let next = PduId { shortroomid, count };
	let shorteventid = self.get_shorteventid_from_pdu_id(&next).await?;

	self.services
		.state
		.get_shortstatehash(shorteventid)
		.await
}

/// Returns the state snapshot recorded at a room timeline count.
///
/// The count is resolved through the room's accepted timeline row and then its
/// event-to-state association.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn get_shortstatehash(
	&self,
	room_id: &RoomId,
	count: PduCount,
) -> Result<ShortStateHash> {
	let shortroomid: ShortRoomId = self
		.services
		.short
		.get_shortroomid(room_id)
		.await
		.map_err(|e| err!(Request(NotFound("Room {room_id:?} not found: {e:?}"))))?;

	let pdu_id = PduId { shortroomid, count };

	let shorteventid = self.get_shorteventid_from_pdu_id(&pdu_id).await?;

	self.services
		.state
		.get_shortstatehash(shorteventid)
		.await
}

/// Returns the room timeline count directly before an encoded PDU ID.
///
/// The boundary is exclusive and need not identify an existing row. Its room
/// component selects the timeline prefix to scan.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn prev_timeline_count(&self, before: &PduId) -> Result<PduCount> {
	let before = Self::pdu_count_to_id(before.shortroomid, before.count, Direction::Backward);

	let pdu_ids = self
		.db
		.pduid_pdu
		.rev_keys_raw_from(&before)
		.ready_try_take_while(|pdu_id: &RawPduId| Ok(pdu_id.is_room_eq(before)))
		.ready_and_then(|pdu_id: RawPduId| Ok(pdu_id.pdu_count()));

	pin_mut!(pdu_ids);
	pdu_ids
		.try_next()
		.await
		.log_err()?
		.ok_or_else(|| err!(Request(NotFound("No earlier PDU's found in room"))))
}

/// Returns the room timeline count directly after an encoded PDU ID.
///
/// The boundary is exclusive and need not identify an existing row. Its room
/// component selects the timeline prefix to scan.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn next_timeline_count(&self, after: &PduId) -> Result<PduCount> {
	let after = Self::pdu_count_to_id(after.shortroomid, after.count, Direction::Forward);

	let pdu_ids = self
		.db
		.pduid_pdu
		.keys_raw_from(&after)
		.ready_try_take_while(|pdu_id: &RawPduId| Ok(pdu_id.is_room_eq(after)))
		.ready_and_then(|pdu_id: RawPduId| Ok(pdu_id.pdu_count()));

	pin_mut!(pdu_ids);
	pdu_ids
		.try_next()
		.await
		.log_err()?
		.ok_or(err!(Request(NotFound("No more PDU's found in room"))))
}

/// Returns the latest normal timeline count at or below an optional bound.
///
/// Backfilled counts are not returned. When no normal event qualifies, the
/// sentinel `PduCount::max()` is returned instead of a not-found error.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
pub async fn last_timeline_count(
	&self,
	room_id: &RoomId,
	upper_bound: Option<PduCount>,
) -> Result<PduCount> {
	let upper_bound = upper_bound.unwrap_or_else(PduCount::max);
	let pdus_rev = self.pdus_rev(None, room_id, None);

	pin_mut!(pdus_rev);
	let last_count = pdus_rev
		.ready_try_skip_while(|&(pducount, _)| Ok(pducount > upper_bound))
		.try_next()
		.await?
		.map(at!(0))
		.filter(|&count| matches!(count, PduCount::Normal(_)))
		.unwrap_or_else(PduCount::max);

	Ok(last_count)
}

/// Returns the indexed event ID nearest a timestamp in one direction.
///
/// Forward lookup selects the first event at or after the timestamp; backward
/// lookup selects the first event at or before it. The stored event timestamp
/// is returned with the ID.
#[implement(Service)]
pub async fn get_event_id_near_ts(
	&self,
	room_id: &RoomId,
	ts: MilliSecondsSinceUnixEpoch,
	dir: Direction,
) -> Result<(MilliSecondsSinceUnixEpoch, OwnedEventId)> {
	self.get_pdu_id_near_ts(room_id, ts, dir)
		.and_then(async |(ts, pdu_id)| {
			self.get_event_id_from_pdu_id(&pdu_id)
				.map_ok(|event_id| (ts, event_id))
				.await
		})
		.await
}

/// Returns the indexed PDU ID nearest a timestamp in one direction.
///
/// Forward lookup selects the first event at or after the timestamp; backward
/// lookup selects the first event at or before it. A room with no qualifying
/// event returns `NotFound`.
#[implement(Service)]
pub async fn get_pdu_id_near_ts(
	&self,
	room_id: &RoomId,
	ts: MilliSecondsSinceUnixEpoch,
	dir: Direction,
) -> Result<(MilliSecondsSinceUnixEpoch, PduId)> {
	let pdu_ids = self.pdu_ids_near_ts(room_id, ts, dir);

	pin_mut!(pdu_ids);
	pdu_ids
		.try_next()
		.await?
		.ok_or_else(|| err!(Request(NotFound("No event found near this timestamp."))))
}

/// Returns the accepted PDU nearest a timestamp in one direction.
///
/// The result contains the selected room-local count and decoded PDU. The
/// current `_user_id` parameter has no effect and no presentation or visibility
/// filtering is applied.
#[implement(Service)]
pub async fn get_pdu_near_ts(
	&self,
	_user_id: Option<&UserId>,
	room_id: &RoomId,
	ts: MilliSecondsSinceUnixEpoch,
	dir: Direction,
) -> Result<PdusIterItem> {
	let pdus = self
		.pdu_ids_near_ts(room_id, ts, dir)
		.map_ok(|(ts, pdu_id)| (ts, pdu_id.into()))
		.and_then(async |(_, pdu_id): (_, RawPduId)| {
			self.get_pdu_from_id(&pdu_id)
				.map_ok(|pdu| (pdu_id.pdu_count(), pdu))
				.await
		});

	pin_mut!(pdus);
	pdus.try_next()
		.await?
		.ok_or_else(|| err!(Request(NotFound("No event found near this timestamp."))))
}

#[implement(Service)]
async fn count_to_id(
	&self,
	room_id: &RoomId,
	count: PduCount,
	dir: Direction,
) -> Result<RawPduId> {
	let shortroomid: ShortRoomId = self
		.services
		.short
		.get_shortroomid(room_id)
		.await
		.map_err(|e| err!(Request(NotFound("Room {room_id:?} not found: {e:?}"))))?;

	Ok(Self::pdu_count_to_id(shortroomid, count, dir))
}

#[implement(Service)]
fn pdu_count_to_id(shortroomid: ShortRoomId, count: PduCount, dir: Direction) -> RawPduId {
	// In raw key order, backfilled zero precedes every stored row. It has no base
	// event, so retaining it keeps the `from` bound exclusive.
	let count = match (count, dir) {
		| (PduCount::Backfilled(0), Direction::Forward) => count,
		| _ => count.saturating_inc(dir),
	};

	let pdu_id = PduId { shortroomid, count };

	pdu_id.into()
}

/// Returns a decoded PDU resolved from a short event ID.
///
/// The short ID is expanded to an event ID before accepted and outlier storage
/// are queried through [`Service::get_pdu`].
#[implement(Service)]
pub async fn get_pdu_from_shorteventid(&self, shorteventid: ShortEventId) -> Result<PduEvent> {
	let event_id: OwnedEventId = self
		.services
		.short
		.get_eventid_from_short(shorteventid)
		.await?;

	self.get_pdu(&event_id).await
}

/// Returns a decoded PDU from accepted or outlier storage.
///
/// Both lookups are polled concurrently, so if duplicate rows exist the first
/// successful lookup determines the returned value.
#[implement(Service)]
pub async fn get_pdu(&self, event_id: &EventId) -> Result<PduEvent> { self.get(event_id).await }

/// Returns a decoded PDU from outlier storage.
///
/// Accepted timeline storage is not consulted, and storage or decoding errors
/// propagate to the caller.
#[implement(Service)]
pub async fn get_outlier_pdu(&self, event_id: &EventId) -> Result<PduEvent> {
	self.get_outlier(event_id).await
}

/// Returns a PDU from the accepted timeline.
///
/// Looks up the accepted record only, without consulting outliers. Storage and
/// decoding errors propagate to the caller.
#[implement(Service)]
pub async fn get_non_outlier_pdu(&self, event_id: &EventId) -> Result<PduEvent> {
	self.get_non_outlier(event_id).await
}

/// Returns the accepted PDU at a room's timeline count.
///
/// A count holding no accepted event in the room is not found.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn get_pdu_at(&self, room_id: &RoomId, count: PduCount) -> Result<PduEvent> {
	let shortroomid = self.shortroomid(room_id).await?;
	let pdu_id: RawPduId = PduId { shortroomid, count }.into();

	self.get_pdu_from_id(&pdu_id).await
}

/// Returns a decoded PDU by its accepted timeline ID.
///
/// The accepted row is read directly without consulting the event-ID mapping
/// or outlier storage.
#[implement(Service)]
pub async fn get_pdu_from_id(&self, pdu_id: &RawPduId) -> Result<PduEvent> {
	self.get_from_id(pdu_id).await
}

/// Returns canonical PDU JSON from accepted or outlier storage.
///
/// Both lookups are polled concurrently, so if duplicate rows exist the first
/// successful lookup determines the returned value.
#[implement(Service)]
pub async fn get_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
	self.get(event_id).await
}

/// Returns canonical PDU JSON from outlier storage.
///
/// Accepted timeline storage is not consulted, and storage or decoding errors
/// propagate to the caller.
#[implement(Service)]
pub async fn get_outlier_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
	self.get_outlier(event_id).await
}

/// Returns the JSON of a PDU from the accepted timeline.
///
/// Looks up the accepted record only, without consulting outliers. Storage and
/// decoding errors propagate to the caller.
#[implement(Service)]
pub async fn get_non_outlier_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
	self.get_non_outlier(event_id).await
}

/// Returns canonical PDU JSON by its accepted timeline ID.
///
/// The accepted row is read directly without consulting the event-ID mapping
/// or outlier storage.
#[implement(Service)]
pub async fn get_pdu_json_from_id(&self, pdu_id: &RawPduId) -> Result<CanonicalJsonObject> {
	self.get_from_id(pdu_id).await
}

/// Deserializes an event from accepted or outlier storage into `T`.
///
/// Both lookups are polled concurrently, so if duplicate rows exist the first
/// successful lookup determines the returned value. If both fail, a storage or
/// decoding error takes precedence over a missing record.
#[implement(Service)]
#[inline]
pub async fn get<T>(&self, event_id: &EventId) -> Result<T>
where
	T: for<'de> Deserialize<'de>,
{
	// Success takes the short-circuiting branch; only two failures are joined.
	let invert = |result: Result<T>| result.map_or_else(Ok, Err);
	let accepted = self.get_non_outlier(event_id).map(invert);
	let outlier = self.get_outlier(event_id).map(invert);

	try_join(accepted, outlier)
		.map(|result| match result {
			| Err(value) => Ok(value),
			| Ok((accepted, outlier)) if accepted.is_missing() => Err(outlier),
			| Ok((accepted, _)) => Err(accepted),
		})
		.await
}

impl FetchEvent for &Service {
	async fn get<T>(self, event_id: &EventId) -> Result<T>
	where
		T: for<'de> Deserialize<'de> + Send,
	{
		Service::get(self, event_id).await
	}

	async fn exists(self, event_id: &EventId) -> Result<bool> {
		let non_outlier = self.non_outlier_pdu_exists(event_id);
		let outlier = self.outlier_pdu_exists(event_id);
		let classify = |first: Error, second: Result| match second {
			| Ok(()) => Ok(true),
			| Err(second) if first.is_not_found() && second.is_not_found() => Ok(false),
			| Err(second) if first.is_not_found() => Err(second),
			| Err(_) => Err(first),
		};

		pin_mut!(non_outlier, outlier);
		match select(non_outlier, outlier).await {
			| Either::Left((Ok(()), _)) | Either::Right((Ok(()), _)) => Ok(true),
			| Either::Left((Err(first), second)) => classify(first, second.await),
			| Either::Right((Err(first), second)) => classify(first, second.await),
		}
	}
}

/// Deserializes an event from outlier storage into `T`.
///
/// Accepted timeline storage is not consulted, and storage or decoding errors
/// propagate to the caller.
#[implement(Service)]
#[inline]
pub async fn get_outlier<T>(&self, event_id: &EventId) -> Result<T>
where
	T: for<'de> Deserialize<'de>,
{
	self.db
		.eventid_outlierpdu
		.get(event_id)
		.await
		.deserialized()
}

/// Deserializes a PDU from the accepted timeline into `T`.
///
/// Resolves the event ID through `eventid_pduid` and reads `pduid_pdu`, without
/// consulting outliers. Storage and decoding errors propagate to the caller.
#[implement(Service)]
#[inline]
pub async fn get_non_outlier<T>(&self, event_id: &EventId) -> Result<T>
where
	T: for<'de> Deserialize<'de>,
{
	let pdu_id = self.get_pdu_id(event_id).await?;

	self.get_from_id(&pdu_id).await
}

/// Deserializes an accepted timeline row into `T` by PDU ID.
///
/// The row is read directly without consulting the event-ID mapping or outlier
/// storage.
#[implement(Service)]
#[inline]
pub async fn get_from_id<T>(&self, pdu_id: &RawPduId) -> Result<T>
where
	T: for<'de> Deserialize<'de>,
{
	self.db.pduid_pdu.get(pdu_id).await.deserialized()
}

/// Reports whether an event exists in accepted or outlier storage.
///
/// The two existence checks run concurrently, and any lookup errors are
/// treated as absence.
#[implement(Service)]
pub async fn pdu_exists<'a>(&'a self, event_id: &'a EventId) -> bool {
	let non_outlier = self.non_outlier_pdu_exists(event_id);
	let outlier = self.outlier_pdu_exists(event_id);

	pin_mut!(non_outlier, outlier);
	select_ok([non_outlier.left_future(), outlier.right_future()])
		.await
		.map(at!(0))
		.is_ok()
}

/// Reports whether every event has an accepted timeline row.
///
/// The probe stops at the first event without one, and an empty input reports
/// true; a lookup error counts as absence. The rows are read one at a time, so
/// callers pass a small set such as one event's references, never a bulk
/// population.
#[implement(Service)]
pub async fn non_outlier_pdus_exist<'a, I>(&self, event_ids: I) -> bool
where
	I: Iterator<Item = &'a EventId> + Send,
{
	event_ids
		.stream()
		.all(|event_id| self.non_outlier_pdu_exists(event_id).is_ok())
		.await
}

/// Returns a future that resolves on the next event-to-PDU mapping mutation.
///
/// Registration against the event-to-PDU mapping is eager, so the watcher is
/// installed before the returned future is first awaited. Accepted insertion
/// is the normal wakeup, but any mutation under the event-ID prefix can resolve
/// the future.
#[implement(Service)]
pub fn watch_event<'a>(&'a self, event_id: &EventId) -> impl Future<Output = ()> + Send + 'a {
	self.db
		.eventid_pduid
		.watch_raw_prefix_once(event_id)
}

/// Checks whether an event has an accepted timeline row.
///
/// The event-to-PDU mapping is resolved first and the target row is then tested
/// without fetching or decoding the PDU.
#[implement(Service)]
pub async fn non_outlier_pdu_exists(&self, event_id: &EventId) -> Result {
	let pduid = self.get_pdu_id(event_id).await?;

	self.db.pduid_pdu.exists(&pduid).await
}

/// Returns the timeline ID of an event appended to the live timeline.
///
/// A backfilled placement is history no live append made, so it reads as none,
/// as do a mapping whose row is missing and a failed read.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
pub async fn live_pdu_id(&self, event_id: &EventId) -> Option<RawPduId> {
	let pdu_id = self
		.get_pdu_id(event_id)
		.await
		.ok()
		.filter(|pdu_id| matches!(pdu_id, RawPduId::Normal(_)))?;

	self.db
		.pduid_pdu
		.exists(&pdu_id)
		.map(|row| row.is_ok().then_some(pdu_id))
		.await
}

/// Checks whether an event has an outlier row.
///
/// Accepted timeline storage is not consulted and the PDU is not fetched or
/// decoded.
#[implement(Service)]
#[inline]
pub async fn outlier_pdu_exists(&self, event_id: &EventId) -> Result {
	self.db.eventid_outlierpdu.exists(event_id).await
}

/// Returns the room-local timeline count assigned to an accepted event.
///
/// The event ID is resolved through the accepted event-to-PDU mapping.
#[implement(Service)]
pub async fn get_pdu_count(&self, event_id: &EventId) -> Result<PduCount> {
	self.get_pdu_id(event_id)
		.await
		.map(RawPduId::pdu_count)
}

/// Returns the short event ID represented by an accepted PDU ID.
///
/// The accepted row supplies the full event ID, which is then resolved through
/// the short-ID service.
#[implement(Service)]
pub async fn get_shorteventid_from_pdu_id(&self, pdu_id: &PduId) -> Result<ShortEventId> {
	let event_id = self.get_event_id_from_pdu_id(pdu_id).await?;

	self.services
		.short
		.get_shorteventid(&event_id)
		.await
}

/// Returns the event ID stored at an accepted PDU ID.
///
/// The accepted row is decoded as a PDU to recover its event ID.
#[implement(Service)]
pub async fn get_event_id_from_pdu_id(&self, pdu_id: &PduId) -> Result<OwnedEventId> {
	let pdu_id: RawPduId = (*pdu_id).into();

	self.get_pdu_from_id(&pdu_id)
		.map_ok(|pdu| pdu.event_id)
		.await
}

/// Returns the accepted PDU ID associated with a short event ID.
///
/// The short ID is first expanded to its full event ID before the timeline
/// mapping is read.
#[implement(Service)]
pub async fn get_pdu_id_from_shorteventid(&self, shorteventid: ShortEventId) -> Result<RawPduId> {
	let event_id: OwnedEventId = self
		.services
		.short
		.get_eventid_from_short(shorteventid)
		.await?;

	self.get_pdu_id(&event_id).await
}

/// Returns the accepted timeline ID associated with an event.
///
/// Outlier storage is not consulted because outliers have no room timeline
/// position.
#[implement(Service)]
pub async fn get_pdu_id(&self, event_id: &EventId) -> Result<RawPduId> {
	self.db
		.eventid_pduid
		.get(event_id)
		.await
		.map(|handle| RawPduId::from(&*handle))
}
