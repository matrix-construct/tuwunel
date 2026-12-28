use futures::{
	Stream, StreamExt, TryFutureExt, TryStreamExt,
	future::{
		Either::{Left, Right},
		ready,
	},
	stream::empty,
};
use ruma::{
	EventId, OwnedEventId, OwnedUserId, UserId,
	api::Direction,
	events::{
		ignored_user_list::IgnoredUserListEventContent, reaction::ReactionEventContent,
		relation::RelationType,
	},
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tuwunel_core::{
	Result,
	arrayvec::ArrayVec,
	implement, is_equal_to,
	utils::{
		json::object_from_str,
		result::NotFound,
		stream::{ReadyExt, TryIgnore, TryReadyExt, TryWidebandExt},
		u64_from_u8,
	},
};
use tuwunel_database::{Txn, keyval::Key};
use tuwunel_matrix::{
	Event, Pdu, PduCount, PduId, RawPduId, Requester, event::RelationTypeEqual,
};

use super::{Service, is_ignored_event};
use crate::{integrity::undecodable_as, rooms::short::ShortRoomId};

type StartKey = ArrayVec<u8, 16>;

/// The relation an event declares in its content.
///
/// The raw `m.relates_to` stays with it, since some types ask for more than the
/// properties every relation requires.
pub(crate) struct Declared<'a> {
	/// The event's `m.relates_to`, a JSON object.
	pub(crate) relates_to: &'a str,

	/// The relation's type.
	pub(crate) rel_type: RelationType,

	/// The event it names in its `event_id`.
	pub(crate) parent_id: OwnedEventId,
}

#[derive(Deserialize)]
struct Content<'a> {
	#[serde(rename = "m.relates_to", borrow)]
	relates_to: Option<&'a RawJsonValue>,
}

#[derive(Deserialize)]
struct Required {
	rel_type: RelationType,
	event_id: OwnedEventId,
}

/// A `tofrom_relation` row's key: the target's count, then the relating event's.
///
/// The target's count leads, so a scan of one target's prefix walks the events
/// relating to it in order.
type RelationKey = ArrayVec<u8, 16>;

/// One row of a checked relation walk.
///
/// It is a related event at its position, or `None` for an index key too short
/// to hold a position or for a related event whose row does not decode.
type Checked = Option<(PduCount, Pdu)>;

/// Parameters controlling a relation-row query.
///
/// The row limit applies before event loading and filtering.
pub struct RelationQuery<'a> {
	/// Numeric room identifier containing the relation rows.
	pub(crate) shortroomid: ShortRoomId,

	/// Event position targeted by each relation row.
	pub(crate) target: PduCount,

	/// Optional exclusive cursor for the first relation row.
	pub(crate) from: Option<PduCount>,

	/// Direction in which relation rows are visited.
	pub(crate) dir: Direction,

	/// Requester, used to filter the unsigned fields private to a sender.
	pub(crate) requester: Option<Requester<'a>>,

	/// Maximum number of raw relation rows to visit.
	pub(crate) limit: usize,
}

/// Parameters for one requester's walk of the events related to a target.
///
/// A recursive walk varies only `target` between levels, so it keeps one query
/// and updates that field.
#[derive(Clone, Copy)]
pub struct RequesterQuery<'a> {
	/// Numeric room identifier containing the relation rows.
	pub shortroomid: ShortRoomId,

	/// Event position targeted by each relation row.
	pub target: PduCount,

	/// Optional exclusive cursor for the first relation row.
	pub from: Option<PduCount>,

	/// Optional exclusive position at which the walk stops.
	pub to: Option<PduCount>,

	/// Direction in which relation rows are visited.
	pub dir: Direction,

	/// Requester, who alone sees the unsigned fields private to its events.
	pub requester: Requester<'a>,

	/// The requester's ignored-user list; `None` ignores nobody.
	pub ignored: Option<&'a IgnoredUserListEventContent>,
}

/// Records that the event at `from` relates to the event at `to`.
///
/// This commits before returning; to commit the record with an event's row,
/// stage it through `stage_relation`. A relation with a backfilled event on
/// either side is not recorded.
#[implement(Service)]
#[tracing::instrument(skip(self, from, to), level = "debug")]
pub fn add_relation(&self, from: PduCount, to: PduCount) {
	if let Some(key) = relation_key(from, to) {
		self.db.tofrom_relation.insert(&key, []);
	}
}

/// Stages the record that the event at `from` relates to the event at `to`
/// into `txn`, as `add_relation` writes it.
///
/// A backfilled event on either side leaves `txn` unchanged.
#[implement(Service)]
pub fn stage_relation(&self, txn: Txn, from: PduCount, to: PduCount) -> Txn {
	relation_key(from, to)
		.into_iter()
		.fold(txn, |mut txn, key| {
			txn.insert_raw(&self.db.tofrom_relation, key, []);
			txn
		})
}

fn relation_key(from: PduCount, to: PduCount) -> Option<RelationKey> {
	// TODO: Relations with backfilled pdus
	let (PduCount::Normal(from), PduCount::Normal(to)) = (from, to) else {
		return None;
	};

	to.to_be_bytes()
		.into_iter()
		.chain(from.to_be_bytes())
		.collect::<RelationKey>()
		.into()
}

/// Query relations of an event to determine if matching any of the trailing
/// arguments. When all criteria are None the mere presence of a relation causes
/// this function to return true.
#[implement(Service)]
pub async fn event_has_relation(
	&self,
	event_id: &EventId,
	user_id: Option<&UserId>,
	rel_type: Option<&RelationType>,
	key: Option<&str>,
) -> bool {
	let Ok(pdu_id) = self.services.timeline.get_pdu_id(event_id).await else {
		return false;
	};

	self.has_relation(pdu_id.into(), user_id, rel_type, key)
		.await
}

/// Query relations of an event by PduId to determine if matching any of the
/// trailing arguments. When all criteria are None the mere presence of a
/// relation causes this function to return true.
#[implement(Service)]
pub async fn has_relation(
	&self,
	target: PduId,
	user_id: Option<&UserId>,
	rel_type: Option<&RelationType>,
	key: Option<&str>,
) -> bool {
	self.get_relations(target.shortroomid, target.count, None, Direction::Forward, None)
		.ready_filter(|(_, pdu)| user_id.is_none_or(is_equal_to!(pdu.sender())))
		.ready_filter(|(_, pdu)| {
			debug_assert!(
				key.is_none() || rel_type.is_none_or(is_equal_to!(&RelationType::Annotation)),
				"key argument only applies to Annotation type relations."
			);

			// When key is supplied we don't need to double-parse the content here and
			// below.
			key.is_some() || rel_type.is_none_or(|rel_type| rel_type.relation_type_equal(&pdu))
		})
		.ready_filter(|(_, pdu)| {
			key.is_none_or(|key| {
				pdu.get_content()
					.map(|content: ReactionEventContent| content.relates_to.key == key)
					.unwrap_or(false)
			})
		})
		.ready_any(|_| true)
		.await
}

/// MSC3440 `related_by_*`: whether any event relates to `target` with a
/// `rel_type` in `rel_types` and a `sender` in `senders`. An empty list is
/// unconstrained on that axis; a single relating event must satisfy both.
#[implement(Service)]
pub async fn has_incoming_relation(
	&self,
	target: PduId,
	senders: &[OwnedUserId],
	rel_types: &[RelationType],
) -> bool {
	self.get_relations(target.shortroomid, target.count, None, Direction::Forward, None)
		.ready_any(|(_, pdu)| {
			let sender_matches =
				senders.is_empty() || senders.iter().any(is_equal_to!(pdu.sender()));

			let rel_type_matches = rel_types.is_empty()
				|| rel_types
					.iter()
					.any(|rel_type| rel_type.relation_type_equal(&pdu));

			sender_matches && rel_type_matches
		})
		.await
}

/// Walks the related events one requester may be shown.
///
/// MSC2675: a redacted child no longer relates to the target, and a child from
/// a sender the requester ignores is never sent to them, so both are skipped.
/// So is an event declaring no relation, such as a plain reply, for which older
/// releases stored a row. The walk stops at `to` before skipping anything, so an
/// event there bounds the walk whether or not it is shown.
#[implement(Service)]
pub fn requester_relations<'a>(
	&'a self,
	RequesterQuery {
		shortroomid,
		target,
		from,
		to,
		dir,
		requester,
		ignored,
	}: RequesterQuery<'a>,
) -> impl Stream<Item = (PduCount, Pdu)> + Send + 'a {
	self.get_relations(shortroomid, target, from, dir, Some(requester))
		.ready_take_while(move |(count, _)| to.is_none_or(|to| count.is_before(to, dir)))
		.ready_filter(move |(_, pdu)| {
			!pdu.is_redacted() && declared(pdu).is_some() && !is_ignored_event(ignored, pdu)
		})
}

/// Reads the relation an event declares, `None` when it relates to nothing.
///
/// MSC2674: a relation is an `m.relates_to` object with both a `rel_type` and an
/// `event_id`; one lacking either is ignored. A plain reply names its target in
/// `m.in_reply_to` and is no relation. The append records exactly the events
/// this reads a relation from.
pub(crate) fn declared(pdu: &Pdu) -> Option<Declared<'_>> {
	let Content { relates_to } = object_from_str(pdu.content().get())?;
	let relates_to = relates_to?.get();
	let Required { rel_type, event_id: parent_id } = object_from_str(relates_to)?;

	Some(Declared { relates_to, rel_type, parent_id })
}

/// Walks related events in the requested direction, dropping read failures.
///
/// The infallible form of [`Service::try_get_relations`]: a child whose row
/// fails to load is left out rather than yielded as an error.
#[implement(Service)]
pub fn get_relations<'a>(
	&'a self,
	shortroomid: ShortRoomId,
	target: PduCount,
	from: Option<PduCount>,
	dir: Direction,
	requester: Option<Requester<'a>>,
) -> impl Stream<Item = (PduCount, Pdu)> + Send + '_ {
	self.try_get_relations(shortroomid, target, from, dir, requester)
		.ignore_err()
}

/// Walks related events in the requested direction, preserving read failures.
///
/// Missing children are skipped; other load and transaction-ID errors are yielded.
#[implement(Service)]
pub fn try_get_relations<'a>(
	&'a self,
	shortroomid: ShortRoomId,
	target: PduCount,
	from: Option<PduCount>,
	dir: Direction,
	requester: Option<Requester<'a>>,
) -> impl Stream<Item = Result<(PduCount, Pdu)>> + Send + '_ {
	self.try_get_relations_limited(RelationQuery {
		shortroomid,
		target,
		from,
		dir,
		requester,
		limit: usize::MAX,
	})
}

/// Walks at most `limit` relation rows, preserving read failures.
///
/// The limit counts missing children before event loading and filtering.
#[implement(Service)]
pub fn try_get_relations_limited<'a>(
	&'a self,
	RelationQuery {
		shortroomid,
		target,
		from,
		dir,
		requester,
		limit,
	}: RelationQuery<'a>,
) -> impl Stream<Item = Result<(PduCount, Pdu)>> + Send + '_ {
	self.relation_keys(target, from, dir)
		.take(limit)
		.map_ok(|to_from| u64_from_u8(&to_from[8..16]))
		.map_ok(PduCount::from_unsigned)
		.wide_and_then(move |count| self.related_pdu(requester, shortroomid, count))
		.ready_try_filter_map(Ok)
}

/// Walks every event related to a target, reading each index key fallibly.
///
/// It walks as [`Service::try_get_relations_limited`] does from the end `dir`
/// leads away from, with no limit, except that a key under the target too short
/// to hold a position comes back as `None` where that walk panics, and so does a
/// child whose row a release build cannot decode. Missing children are skipped,
/// and storage errors are yielded.
#[implement(Service)]
pub fn try_get_relations_checked(
	&self,
	shortroomid: ShortRoomId,
	target: PduCount,
	dir: Direction,
) -> impl Stream<Item = Result<Checked>> + Send + '_ {
	self.relation_keys(target, None, dir)
		.map_ok(|to_from| {
			to_from
				.get(8..16)
				.map(u64_from_u8)
				.map(PduCount::from_unsigned)
		})
		.wide_and_then(move |count| match count {
			| None => Left(ready(Ok(Some(None)))),
			| Some(count) => Right(
				self.related_pdu_checked(shortroomid, count)
					.map_ok(|related| related.map(Some))
					.or_else(|error| ready(undecodable_as(error, Some(None)))),
			),
		})
		.ready_try_filter_map(Ok)
}

/// Loads a related event as `related_pdu` does for no user, decoding its row as
/// a release build does.
///
/// A debug build of that function panics on a row holding a further record after
/// the event's, beyond one trailing separator.
#[implement(Service)]
async fn related_pdu_checked(
	&self,
	shortroomid: ShortRoomId,
	count: PduCount,
) -> Result<Option<(PduCount, Pdu)>> {
	let pdu_id: RawPduId = PduId { shortroomid, count }.into();

	let pdu = self
		.services
		.timeline
		.get_from_id_checked(&pdu_id)
		.await
		.optional()?
		.map(|pdu: Pdu| (count, pdu.without_private_unless_sender(None)));

	Ok(pdu)
}

/// Walks the index keys of the events related to a target.
///
/// `from` is exclusive, and without one the walk starts at the end `dir` leads
/// away from. Each key begins with the target's count.
#[implement(Service)]
fn relation_keys(
	&self,
	target: PduCount,
	from: Option<PduCount>,
	dir: Direction,
) -> impl Stream<Item = Result<Key<'_>>> + Send + '_ {
	let target = target.to_be_bytes();

	// Only normal counts are indexed, so a backfilled bound precedes every child.
	let from = match (from, dir) {
		| (Some(PduCount::Backfilled(_)), Direction::Backward) => return empty().left_stream(),
		| (Some(PduCount::Backfilled(_)) | None, Direction::Forward) => PduCount::default(),
		| (None, Direction::Backward) => PduCount::max(),
		| (Some(from), dir) => from.saturating_inc(dir),
	}
	.to_be_bytes();

	let start: StartKey = target.into_iter().chain(from).collect();
	let start = start.as_slice();

	match dir {
		| Direction::Backward => self
			.db
			.tofrom_relation
			.rev_raw_keys_from(start)
			.left_stream(),

		| Direction::Forward => self
			.db
			.tofrom_relation
			.raw_keys_from(start)
			.right_stream(),
	}
	.ready_try_take_while(move |key| Ok(key.starts_with(&target)))
	.right_stream()
}

#[implement(Service)]
async fn related_pdu(
	&self,
	requester: Option<Requester<'_>>,
	shortroomid: ShortRoomId,
	count: PduCount,
) -> Result<Option<(PduCount, Pdu)>> {
	let pdu_id: RawPduId = PduId { shortroomid, count }.into();

	let pdu = self
		.services
		.timeline
		.get_pdu_from_id(&pdu_id)
		.await
		.optional()?
		.map(|pdu| (count, pdu.without_private_unless_sender(requester)));

	Ok(pdu)
}
