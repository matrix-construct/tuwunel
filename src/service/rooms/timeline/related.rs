//! Reads an accepted event's relations before its count is taken, and stages
//! their rows in the event's write.
//!
//! The rows are side data: a target that cannot be read is not related. A
//! thread root this server does not hold leaves the reply outside any thread.
//! One it holds and cannot read does too, and the append returns that read
//! error when its effects return none of their own.

use ruma::{
	EventId,
	events::{relation::RelationType, room::encrypted::Relation},
};
use serde_json::from_str;
use tuwunel_core::{Result, implement, warn};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	Event,
	pdu::{PduCount, PduEvent, RawPduId},
};

use super::Service;
use crate::rooms::{
	pdu_metadata::{Declared, declared, typed_relations::Relation as TypedRelation},
	short::ShortRoomId,
	threads::Recording,
};

/// The recording of the thread a reply joins, `None` when the event joins no
/// thread this server holds the root of, or the error reading that root gave.
type Thread<'a> = Result<Option<Recording<'a>>>;

/// An accepted event's relations, read before its count is taken so the reads
/// hold no count.
pub(super) struct Related<'a> {
	/// The event its `m.relates_to` names.
	target: Option<Target>,

	/// An edit's or a reference's indexed relation.
	typed: Option<TypedRelation>,

	/// The thread a reply joins.
	thread: Thread<'a>,
}

/// An event a relation names, found before the relating event's count is
/// taken.
///
/// The relating event's own row is not committed when its relations are read,
/// so an event naming itself takes the position it is staged at. The append
/// stages relation rows only for a target in the same room: the insert lock
/// held through the write is that room's, and a reader rebuilds a related
/// event's ID in the target's room.
#[derive(Clone, Copy)]
enum Target {
	/// The relating event itself.
	Itself,

	/// A stored event in the relating event's room, at its position.
	Stored(RawPduId),

	/// A stored event in another room.
	Elsewhere,
}

/// What an event's relation adds beside its relation row.
enum Kind {
	/// Nothing: a relation of any other type.
	Other,

	/// An edit or a reference, indexed by its type under its parent.
	Typed(RelationType),

	/// A thread reply, recorded in its root's thread.
	Thread,
}

/// Reads the relations of `pdu`, in the room at `shortroomid`, before its count
/// is taken.
///
/// The caller holds the room's state and insert locks from these reads through
/// the event's write. The state lock serializes every writer of a thread root's
/// summary, participants and listing; the insert lock keeps a backfill or a
/// purge from placing or deleting an event the reads found.
///
/// # Errors
///
/// Returns an error when an edit's or a reference's own short ID cannot be
/// read, before any count is taken.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn related<'a>(
	&'a self,
	pdu: &'a PduEvent,
	shortroomid: ShortRoomId,
) -> Result<Related<'a>> {
	let Some(Declared { relates_to, rel_type, parent_id }) = declared(pdu) else {
		return Ok(targeting(None));
	};

	// Kept whole: the relation row skips a failed lookup, a thread returns it.
	let lookup = self.target(pdu, &parent_id, shortroomid).await;
	let target = lookup.as_ref().ok().copied();

	let related = match kind(&rel_type, relates_to) {
		| Kind::Other => targeting(target),
		| Kind::Typed(rel_type) => {
			let typed = self.typed(target, pdu, &rel_type).await?;

			Related { typed, ..targeting(target) }
		},
		| Kind::Thread => {
			let thread = self.thread(lookup, pdu).await;

			Related { thread, ..targeting(target) }
		},
	};

	Ok(related)
}

/// Stages the rows of `related` for the event at `pdu_id` into `txn`.
///
/// Returns the error reading the thread's root gave, if any, which the append
/// returns when the event's effects return none of their own.
#[implement(Service)]
pub(super) fn stage_related(
	&self,
	txn: Txn,
	related: Related<'_>,
	pdu_id: RawPduId,
	pdu: &PduEvent,
) -> (Txn, Result) {
	let Related { target, typed, thread } = related;
	let (pdu_metadata, threads) = (&self.services.pdu_metadata, &self.services.threads);
	let count = pdu_id.pdu_count();
	let at = |target| position(target, count);

	let txn = target
		.and_then(at)
		.into_iter()
		.fold(txn, |txn, to| pdu_metadata.stage_relation(txn, count, to));

	let txn = typed
		.zip(target.and_then(at))
		.into_iter()
		.fold(txn, |txn, (typed, parent)| {
			pdu_metadata.stage_typed_relation(txn, typed, parent, pdu, pdu_id.into())
		});

	let recording = match thread {
		| Ok(recording) => recording,
		| Err(error) => return (txn, Err(error)),
	};

	let txn = recording
		.into_iter()
		.fold(txn, |txn, recording| threads.stage_reply(txn, recording, count, pdu));

	(txn, Ok(()))
}

fn targeting<'a>(target: Option<Target>) -> Related<'a> {
	Related { target, typed: None, thread: Ok(None) }
}

/// Classifies the event `event_id` names against the room at `shortroomid`.
///
/// An event naming itself is resolved before any lookup, which would miss its
/// uncommitted row.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn target(
	&self,
	pdu: &PduEvent,
	event_id: &EventId,
	shortroomid: ShortRoomId,
) -> Result<Target> {
	if event_id == pdu.event_id() {
		return Ok(Target::Itself);
	}

	let id = self
		.get_pdu_id(event_id)
		.await
		.inspect_err(|error| {
			if !error.is_not_found() {
				warn!(%event_id, %error, "Relation target unreadable");
			}
		})?;

	let target = if id.shortroomid() == shortroomid.to_be_bytes() {
		Target::Stored(id)
	} else {
		Target::Elsewhere
	};

	Ok(target)
}

/// Tells what a relation adds beside its row.
///
/// Ruma decides, since its thread also has an unstable name, and a relation it
/// cannot parse adds nothing. An `m.annotation` needs no parsing here.
fn kind(rel_type: &RelationType, relates_to: &str) -> Kind {
	if *rel_type == RelationType::Annotation {
		return Kind::Other;
	}

	match from_str(relates_to) {
		| Ok(Relation::Replacement(_)) => Kind::Typed(RelationType::Replacement),
		| Ok(Relation::Reference(_)) => Kind::Typed(RelationType::Reference),
		| Ok(Relation::Thread(_)) => Kind::Thread,
		| _ => Kind::Other,
	}
}

/// Reads the indexed relation of an edit or a reference under `parent`, the
/// event its `m.relates_to` names.
///
/// A backfilled parent is not indexed, so its child's short ID is not
/// allocated.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn typed(
	&self,
	parent: Option<Target>,
	pdu: &PduEvent,
	rel_type: &RelationType,
) -> Result<Option<TypedRelation>> {
	let Some(Target::Itself | Target::Stored(RawPduId::Normal(_))) = parent else {
		return Ok(None);
	};

	self.services
		.pdu_metadata
		.typed_relation(pdu, rel_type)
		.await
}

/// Reads the thread a reply joins, `lookup` having looked for its root.
///
/// A root this server does not hold has no thread to record in, which is no
/// fault of the reply. A reply cannot root its own thread, and its row is not
/// committed yet when the root would be read.
#[implement(Service)]
async fn thread<'a>(&'a self, lookup: Result<Target>, pdu: &PduEvent) -> Thread<'a> {
	let root_id = match lookup {
		| Ok(Target::Itself | Target::Elsewhere) => return Ok(None),
		| Err(error) if error.is_not_found() => return Ok(None),
		| Ok(Target::Stored(root_id)) => Ok(root_id),
		| Err(error) => Err(error),
	};

	self.services
		.threads
		.thread_reply(root_id, pdu)
		.await
}

fn position(target: Target, own: PduCount) -> Option<PduCount> {
	match target {
		| Target::Itself => Some(own),
		| Target::Stored(id) => Some(id.pdu_count()),
		| Target::Elsewhere => None,
	}
}
