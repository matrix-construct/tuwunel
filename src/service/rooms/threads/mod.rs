use std::{iter::once, pin::pin, sync::Arc};

use futures::{
	Stream, StreamExt, TryFutureExt, TryStreamExt,
	future::{join3, ready},
};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, EventId, OwnedEventId, OwnedUserId, RoomId, UInt,
	UserId,
	api::{Direction, client::threads::get_threads::v1::IncludeThreads},
	events::{TimelineEventType, relation::RelationType, room::encrypted::Relation},
	uint,
};
use serde::Deserialize;
use tuwunel_core::{
	Err, Error, Result, err, error, implement,
	itertools::Itertools,
	utils::{
		BoolExt, ReadyExt,
		result::{LogErr, NotFound},
		stream::{TryBroadbandExt, TryIgnore, TryReadyExt, WidebandExt},
	},
};
use tuwunel_database::{Deserialized, Map, Txn};
use tuwunel_matrix::{
	Event, Pdu,
	pdu::{PduCount, PduEvent, PduId, RawPduId, Requester},
};

use self::summary::{
	counts_replies, omit_thread_latest, restart_thread_bundle, set_thread_count,
	set_thread_latest, thread_bundle, thread_count, thread_latest, thread_reply_json,
};
pub(crate) use self::{recording::Recording, summary::thread_bundle_mut};
use crate::{
	integrity::{undecodable_as, unretryable_as},
	rooms::{
		pdu_metadata::RelationQuery,
		timeline::{ExtractRelatesTo, Mapped},
	},
};

mod recording;
mod summary;
#[cfg(test)]
mod tests;

/// Maximum relation hops walked when resolving thread membership, per
/// the Matrix v1.4 spec recommendation (also MSC3771/MSC3773).
const MAX_THREAD_HOPS: usize = 3;

#[derive(Deserialize)]
struct ExtractThreadRelation {
	#[serde(rename = "m.relates_to")]
	relates_to: ThreadRelation,
}

#[derive(Deserialize)]
struct ThreadRelation {
	rel_type: RelationType,
	event_id: OwnedEventId,
}

pub struct Service {
	db: Data,
	services: Arc<crate::services::OnceServices>,
}

pub(super) struct Data {
	threadid_userids: Arc<Map>,
	threadactivityid_rootid: Arc<Map>,
	threadrootid_latestcount: Arc<Map>,
}

/// The search for a thread's newest remaining reply, a summary's latest event.
type LatestReply = Result<Option<CanonicalJsonValue>>;

/// A redacted reply's thread root, read before the redaction's write.
///
/// It carries the root's row key and the latest-reply search, not the row:
/// staging reads the row through the write, where the event's own thread
/// recording may have rewritten it.
pub(crate) struct ReplyRoot {
	id: RawPduId,

	/// The search, made when the root's stored latest event was the redacted
	/// one.
	latest: Option<LatestReply>,
}

/// A thread root rewritten for the redaction of one of its replies.
///
/// A root left with no replies also leaves the room's thread list.
pub(crate) struct RedactedRoot {
	id: RawPduId,
	pdu: CanonicalJsonObject,

	/// No reply remains, so the thread's listing and participants go.
	emptied: bool,

	/// The activity row listing an emptied thread, when its pointer was read.
	activity: Option<RawPduId>,

	/// The redaction's sender, when the redaction's own reply is all the
	/// thread has left; the participants start again from the root's sender
	/// and it.
	restart_sender: Option<OwnedUserId>,
}

/// A thread root's stored summary set against its replies.
///
/// Rewriting the root with these values brings its summary back in line.
pub(crate) struct Recount {
	/// The count the summary holds.
	pub(crate) stored: Option<UInt>,

	/// The count the replies give, or the stored one for a backfilled root.
	pub(crate) counted: Option<UInt>,

	/// Whether the summary's latest reply is gone or redacted.
	pub(crate) stale_latest: bool,

	/// The newest reply, to replace a stale latest reply, or none to drop the summary.
	pub(crate) newest: Option<CanonicalJsonValue>,

	/// Relations under the root left uncounted, their index key too short to hold
	/// a position or their reply's row undecodable.
	pub(crate) malformed: usize,

	/// Whether the summary's latest reply has a timeline mapping or row that
	/// does not decode.
	pub(crate) malformed_latest: bool,
}

/// What became of a summary's latest reply.
///
/// The recount replaces a stale latest reply, and leaves one whose mapping or
/// row does not decode for its caller to report.
enum Latest {
	/// The reply is stored and unredacted, or the summary names none.
	Current,

	/// The reply is gone or redacted.
	Stale,

	/// The reply's timeline mapping is not a PDU id, or its row does not decode.
	Malformed,
}

impl ReplyRoot {
	/// Returns the root's row key.
	///
	/// Staging uses it to read the root after the redaction's own thread
	/// recording.
	#[inline]
	pub(crate) fn id(&self) -> &RawPduId { &self.id }
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				threadid_userids: args.db["threadid_userids"].clone(),
				threadactivityid_rootid: args.db["threadactivityid_rootid"].clone(),
				threadrootid_latestcount: args.db["threadrootid_latestcount"].clone(),
			},
			services: args.services.clone(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Resolves the thread root for `event` by walking up `m.relates_to`
	/// links, bounded at `MAX_THREAD_HOPS`. Returns `None` for events
	/// that belong to the main timeline. Redaction events carry no
	/// `m.relates_to` of their own; their thread is resolved from the
	/// redacted target event per MSC3771/MSC3773.
	pub async fn get_thread_id<E>(&self, event: &E) -> Option<OwnedEventId>
	where
		E: Event,
	{
		let initial = match event.get_content::<ExtractThreadRelation>() {
			| Ok(t) => Some(t.relates_to),
			| Err(_) => self.relates_to_via_redaction_target(event).await,
		};

		let mut relates_to = initial?;

		for _ in 0..MAX_THREAD_HOPS {
			if relates_to.rel_type == RelationType::Thread {
				return Some(relates_to.event_id);
			}

			relates_to = self
				.services
				.timeline
				.get_pdu(&relates_to.event_id)
				.await
				.ok()?
				.get_content::<ExtractThreadRelation>()
				.ok()?
				.relates_to;
		}

		None
	}

	/// Resolve a redaction event's thread by looking through to the
	/// redacted target. Returns `None` for non-redaction events and for
	/// redactions whose target is unknown or carries no thread relation.
	async fn relates_to_via_redaction_target<E>(&self, event: &E) -> Option<ThreadRelation>
	where
		E: Event,
	{
		if *event.kind() != TimelineEventType::RoomRedaction {
			return None;
		}

		let room_rules = self
			.services
			.state
			.get_room_version_rules(event.room_id())
			.await
			.ok()?;

		let target_id = event.redacts_id(&room_rules)?;

		self.services
			.timeline
			.get_pdu(&target_id)
			.await
			.ok()?
			.get_content::<ExtractThreadRelation>()
			.ok()
			.map(|t| t.relates_to)
	}

	/// `get_thread_id` for an event referenced by id; events missing
	/// locally resolve to `None` (the main timeline).
	pub async fn get_thread_id_for_event(&self, event_id: &EventId) -> Option<OwnedEventId> {
		let pdu = self
			.services
			.timeline
			.get_pdu(event_id)
			.await
			.ok()?;

		self.get_thread_id(&pdu).await
	}

	/// Records a reply in the thread rooted at `root_event_id`, in one write.
	///
	/// The root's stored `m.thread` summary counts the reply as its latest, the
	/// reply's sender joins the participants, and a timeline reply lists the
	/// thread at its position. A root in another room, a state event or a
	/// relation's child roots no thread, so nothing is recorded, while the reply
	/// itself is still accepted (MSC3440). The caller holds the room's state and
	/// insert locks from the root's lookup through the write.
	pub async fn add_to_thread<E>(
		&self,
		root_event_id: &EventId,
		pdu_id: RawPduId,
		event: &E,
	) -> Result
	where
		E: Event,
	{
		let root_id = self
			.services
			.timeline
			.get_pdu_id(root_event_id)
			.await;

		let Some(recording) = self.thread_reply(root_id, event).await? else {
			return Ok(());
		};

		let recording = recording.replied(pdu_id.pdu_count(), event);

		self.recording_txn(recording).execute();
		Ok(())
	}

	/// Streams the room's thread roots served to a requester, latest activity
	/// first.
	///
	/// Only threads whose latest activity precedes the exclusive `count` are
	/// listed, and under [`IncludeThreads::Participated`] only those the
	/// requester took part in. Activity rows a thread has moved past are skipped
	/// and reaped.
	pub fn threads_until<'a>(
		&'a self,
		requester: Requester<'a>,
		room_id: &'a RoomId,
		count: PduCount,
		include: &'a IncludeThreads,
	) -> impl Stream<Item = Result<(PduCount, PduEvent)>> + Send {
		let participated = matches!(include, IncludeThreads::Participated);

		self.services
			.short
			.get_shortroomid(room_id)
			.map_ok(move |shortroomid| PduId {
				shortroomid,
				count: count.saturating_sub(1),
			})
			.map_ok(Into::into)
			.map_ok(move |current| {
				self.live_threads_from(requester, participated, current)
					.map(Ok)
			})
			.try_flatten_stream()
	}

	/// Resolve one activity row to its thread root, skipping and reaping rows
	/// the validity pointer has left behind.
	async fn live_thread(
		&self,
		requester: Requester<'_>,
		participated: bool,
		activity_id: RawPduId,
		root_id: RawPduId,
	) -> Option<(PduCount, PduEvent)> {
		let count = activity_id.pdu_count();
		let pointer = self.latest_count(&root_id).await.ok()?;

		if count != pointer {
			// A row ahead of the pointer is a write in flight; only rows behind
			// the pointer are dead and safe to reap.
			if count < pointer {
				self.db
					.threadactivityid_rootid
					.remove(&activity_id);
			}

			return None;
		}

		if participated
			&& !self
				.is_participant(&root_id, requester.user_id)
				.await
		{
			return None;
		}

		let pdu = self
			.services
			.timeline
			.get_pdu_from_id(&root_id)
			.await
			.ok()?
			.without_private_unless_sender(Some(requester));

		Some((count, pdu))
	}

	async fn is_participant(&self, root_id: &RawPduId, user_id: &UserId) -> bool {
		self.db
			.threadid_userids
			.get(root_id)
			.await
			.is_ok_and(|participants| lists_participant(&participants, user_id))
	}

	/// Stages a thread's participant list, replacing the stored row.
	///
	/// Each user is written once, in the order first seen.
	pub(super) fn update_participants<'a, I>(
		&self,
		txn: &mut Txn,
		root_id: &RawPduId,
		participants: I,
	) where
		I: IntoIterator<Item = &'a [u8]>,
	{
		let users = participants
			.into_iter()
			.unique()
			.collect::<Vec<_>>()
			.join(&[0xFF][..]);

		txn.insert_raw(&self.db.threadid_userids, root_id, &users);
	}

	pub(super) async fn get_participants(&self, root_id: &RawPduId) -> Result<Vec<OwnedUserId>> {
		self.db
			.threadid_userids
			.get(root_id)
			.await
			.deserialized()
	}

	/// MSC3816: whether `user_id` has participated in the thread rooted at
	/// `root_event_id`, having sent the root event or a threaded reply to it.
	pub async fn user_participated(&self, root_event_id: &EventId, user_id: &UserId) -> bool {
		let Ok(root_id) = self
			.services
			.timeline
			.get_pdu_id(root_event_id)
			.await
		else {
			return false;
		};

		self.is_participant(&root_id, user_id).await
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub(super) async fn delete_all_rooms_threads(&self, room_id: &RoomId) -> Result {
		let Ok(shortroomid) = self.services.short.get_shortroomid(room_id).await else {
			return Ok(());
		};

		join3(
			self.db.threadid_userids.del_prefix(&shortroomid),
			self.db
				.threadactivityid_rootid
				.del_prefix(&shortroomid),
			self.db
				.threadrootid_latestcount
				.del_prefix(&shortroomid),
		)
		.await;

		Ok(())
	}

	/// Rebuild the thread activity index from every thread root.
	///
	/// Clears first so a partial or stale index is replaced wholesale, and leaves
	/// out a root whose summary counts no reply. A clear or a scan that fails, or
	/// a passing fault in the read of an event, fails the rebuild so a
	/// marker-gated caller retries. Any other failed root or malformed key is
	/// logged and skipped, a corrupt event row included, since no retry reads it.
	pub async fn rebuild_thread_activity(&self) -> Result {
		self.db.threadactivityid_rootid.clear().await?;
		self.db.threadrootid_latestcount.clear().await?;

		let unreadable = self
			.db
			.threadid_userids
			.raw_keys()
			.ready_try_filter_map(|key| Ok(root_id(key).log_err().ok()))
			.broad_and_then(async |root_id| {
				self.index_thread_activity(root_id)
					.inspect_err(|error| error!(?root_id, %error, "Thread activity not indexed."))
					.await
					.or_else(unreadable_only)
			})
			.ready_filter(Result::is_err)
			.count()
			.await;

		if unreadable > 0 {
			return Err!(Database("{unreadable} thread roots could not be read"));
		}

		Ok(())
	}

	#[tracing::instrument(skip(self), level = "trace")]
	async fn index_thread_activity(&self, root_id: RawPduId) -> Result {
		let Some(pdu) = self.rebuilt_root(&root_id).await? else {
			return Ok(());
		};

		// A redaction unlists its thread under this lock.
		let room_id: &RoomId = pdu.get("room_id").try_into()?;
		let _lock = self.services.state.mutex.lock(room_id).await;
		let root: PduId = root_id.into();
		let replies = self
			.services
			.pdu_metadata
			.try_get_relation_counts(root.count, Direction::Backward)
			.ready_try_filter_map(Ok)
			.try_filter_map(async |count| self.reply_at(&root_id, count).await);

		// A backfilled root's replies are not in the relation index, so its summary decides.
		let latest = match pin!(replies).try_next().await? {
			| Some(latest) => latest,
			| None if self.root_counts_replies(&root_id).await? => root.count,
			| None => return Ok(()),
		};

		self.activity_txn(root_id, latest).execute();

		Ok(())
	}

	/// Rebuilds stored thread counts and removes redacted latest replies.
	///
	/// Each root is locked and walked once; an unredacted stored latest is kept,
	/// and a backfilled root keeps its count. Returns the numbers of rewritten
	/// and failed roots, counting malformed keys as failed and skipping missing
	/// bundles. If the scan of the roots fails, the walk stops and returns its
	/// error.
	#[tracing::instrument(skip_all, level = "debug")]
	pub async fn rebuild_thread_summaries(&self) -> Result<(usize, usize)> {
		// get_relations already fans out per root, so a concurrent outer stage nests fan-outs.
		self.db
			.threadid_userids
			.raw_keys()
			.map_ok(root_id)
			.and_then(async |root_id| {
				let rebuilt = ready(root_id)
					.and_then(|root_id| self.rebuild_thread_summary(root_id))
					.await
					.log_err();

				Ok(rebuilt)
			})
			.ready_try_fold((0_usize, 0_usize), |counts, rebuilt| {
				Ok(count_root(counts, &rebuilt))
			})
			.await
	}
}

/// Reads a root for the activity rebuild.
///
/// Returns `None` for a missing or permanently unreadable root.
#[implement(Service)]
async fn rebuilt_root(&self, root_id: &RawPduId) -> Result<Option<CanonicalJsonObject>> {
	self.try_summary_root(root_id)
		.or_else(|error| ready(passed_over(root_id, error)))
		.await
}

/// Returns an event's position when it is a reply in the root's thread.
///
/// Returns `None` for a missing or permanently unreadable event too.
#[implement(Service)]
#[tracing::instrument(skip(self), level = "trace")]
async fn reply_at(&self, root_id: &RawPduId, count: PduCount) -> Result<Option<PduCount>> {
	let PduId { shortroomid, .. } = PduId::from(*root_id);
	let pdu_id: RawPduId = PduId { shortroomid, count }.into();
	let pdu: Option<Pdu> = self
		.services
		.timeline
		.get_from_id_checked(&pdu_id)
		.await
		.optional()
		.or_else(|error| passed_over(root_id, error))?;

	let is_reply = |pdu: Pdu| {
		pdu.get_content()
			.is_ok_and(|content: ExtractThreadRelation| {
				content.relates_to.rel_type == RelationType::Thread
			})
	};

	let position = pdu.is_some_and(is_reply).then_some(count);

	Ok(position)
}

/// Walks the room's activity rows down from `current`, yielding each live
/// thread root the requester is shown.
///
/// The walk starts at `current` inclusive, so a caller with an exclusive bound
/// hands it the count just below.
#[implement(Service)]
fn live_threads_from<'a>(
	&'a self,
	requester: Requester<'a>,
	participated: bool,
	current: RawPduId,
) -> impl Stream<Item = (PduCount, PduEvent)> + Send + 'a {
	self.db
		.threadactivityid_rootid
		.rev_raw_stream_from(&current)
		.ignore_err()
		.map(|(key, root_id)| (RawPduId::from(key), RawPduId::from(root_id)))
		.ready_take_while(move |(activity_id, _)| {
			activity_id.shortroomid() == current.shortroomid()
		})
		.wide_filter_map(move |(activity_id, root_id)| {
			self.live_thread(requester, participated, activity_id, root_id)
		})
}

/// Reads a redacted reply's thread root before the redaction's write.
///
/// Resolves the root in the reply's room and, when its stored latest event is
/// the reply and other replies remain, searches for the newest remaining one,
/// which the room's insert lock keeps current until the write. For a stored
/// reason the search starts before its position, `below`; during an append the
/// reason is not stored yet, and the search starts at the newest row. A
/// missing root
/// returns `None` and a failed read of it is logged. A failed latest-reply
/// read is kept, and logged by staging only if the root's summary as the write
/// reads it still needs the search.
#[implement(Service)]
pub(crate) async fn reply_root(
	&self,
	root_event_id: &EventId,
	reply_id: &RawPduId,
	reply_event_id: &EventId,
	below: Option<PduCount>,
) -> Option<ReplyRoot> {
	matches!(reply_id.pdu_count(), PduCount::Normal(_)).into_option()?;

	let root_id = self
		.services
		.timeline
		.get_pdu_id(root_event_id)
		.await
		.optional()
		.log_err()
		.ok()??;

	root_id
		.shortroomid()
		.eq(&reply_id.shortroomid())
		.into_option()?;

	let root = self.summary_root(&root_id).await?;
	let count = thread_count(&root).and_then(|count| count.checked_sub(uint!(1)));
	let search = thread_latest(&root) == Some(reply_event_id.as_str()) && count != Some(uint!(0));
	let latest = search
		.then_async(|| self.latest_thread_reply(root_id, reply_event_id, below))
		.await;

	Some(ReplyRoot { id: root_id, latest })
}

/// Returns the root row changed by redacting a counted thread reply, `root`
/// being the row as the redaction's write reads it.
///
/// The caller holds the room lock while the count decreases and the latest
/// reply is replaced. A bounded miss omits the latest event while preserving
/// the count; when no reply remains, the whole bundle is removed and the result
/// carries what unlisting the thread needs. When `reason` is the sole remaining
/// reply, it supplies the new summary and its sender joins the root's in the
/// participant list. Unchanged summaries return `None`.
#[implement(Service)]
pub(crate) async fn redacted_reply_root<E: Event>(
	&self,
	ReplyRoot { id: root_id, latest }: ReplyRoot,
	root: CanonicalJsonObject,
	reply_event_id: &EventId,
	reason: &E,
) -> Option<RedactedRoot> {
	let redaction_id = reason.event_id();
	let count = thread_count(&root).and_then(|count| count.checked_sub(uint!(1)));
	let stored_latest = thread_latest(&root);
	let replace = stored_latest == Some(reply_event_id.as_str());
	let search = replace && count != Some(uint!(0));

	// Searched before the write: only a stored summary makes the reply its
	// latest, the redaction's own staging making only itself the latest.
	let latest = search.then(|| latest.and_then(|latest| latest.log_err().ok().flatten()));
	let changed = count.is_some() || latest.is_some();

	changed.into_option()?;

	let restart = latest.is_none()
		&& count == Some(uint!(1))
		&& stored_latest == Some(redaction_id.as_str());

	let pdu = match (count, latest) {
		| (Some(count), _) if count == uint!(0) => set_thread_latest(root, None),
		| _ if restart => restart_thread_bundle(root),
		| (_, None) => set_thread_count(root, count),
		| (_, Some(None)) => omit_thread_latest(set_thread_count(root, count)),
		| (_, Some(Some(latest))) =>
			set_thread_latest(set_thread_count(root, count), Some(latest)),
	};

	let emptied = !counts_replies(&pdu);
	let restart_sender = restart.then(|| reason.sender().to_owned());
	let activity = emptied
		.then_async(|| self.listed_activity(root_id))
		.await
		.flatten();

	Some(RedactedRoot {
		id: root_id,
		pdu,
		emptied,
		activity,
		restart_sender,
	})
}

/// Stages the root row a reply's redaction rewrote.
///
/// An emptied thread leaves the thread list, and its participants go with it
/// so a later reply starts the thread afresh. When the redaction is the sole
/// remaining reply, the participant list starts again with the root's sender
/// and the redaction's. Older activity rows the list has not reaped yet stay
/// behind unlisted until a later reply or a rebuild.
#[implement(Service)]
pub(crate) fn stage_redacted_root(&self, txn: &mut Txn, root: &RedactedRoot) {
	let RedactedRoot {
		id,
		pdu,
		emptied,
		activity,
		restart_sender,
	} = root;

	self.services.timeline.stage_json(txn, id, pdu);

	if *emptied {
		txn.del_raw(&self.db.threadid_userids, id);
		txn.del_raw(&self.db.threadrootid_latestcount, id);
	}

	if let Some(activity) = activity {
		txn.del_raw(&self.db.threadactivityid_rootid, activity);
	}

	if let Some(sender) = restart_sender {
		let root_sender = pdu
			.get("sender")
			.and_then(CanonicalJsonValue::as_str)
			.map(str::as_bytes);

		let participants = root_sender
			.into_iter()
			.chain(once(sender.as_bytes()));

		self.update_participants(txn, id, participants);
	}
}

fn lists_participant(row: &[u8], user_id: &UserId) -> bool {
	participants(row).any(|user| user == user_id.as_bytes())
}

/// Splits a stored participant row into its user IDs.
///
/// The row separates user IDs with `0xFF` and is compared as bytes, so it
/// needs no decoding.
fn participants(row: &[u8]) -> impl Iterator<Item = &[u8]> { row.split(|&byte| byte == 0xFF) }

#[implement(Service)]
async fn summary_root(&self, root_id: &RawPduId) -> Option<CanonicalJsonObject> {
	self.try_summary_root(root_id)
		.await
		.log_err()
		.ok()?
}

#[implement(Service)]
async fn try_summary_root(&self, root_id: &RawPduId) -> Result<Option<CanonicalJsonObject>> {
	self.services
		.timeline
		.get_pdu_json_from_id(root_id)
		.await
		.optional()
}

/// The newest unredacted reply but `excluding`, as a summary's latest event.
///
/// For a stored reason, the walk starts before its position, `below`, so the
/// reason's rows spend none of the limit. During an append, the walk starts at
/// the newest row.
#[implement(Service)]
async fn latest_thread_reply(
	&self,
	root_id: RawPduId,
	excluding: &EventId,
	below: Option<PduCount>,
) -> LatestReply {
	let limit = self
		.services
		.server
		.config
		.rooms
		.redaction
		.thread_latest_reply_search_limit;

	let replies = self
		.walk_thread_replies(root_id, Direction::Backward, below, limit)
		.ready_try_filter(|(_, pdu)| pdu.event_id != excluding);

	pin!(replies)
		.try_next()
		.await
		.map(|reply| reply.and_then(|(_, pdu)| thread_reply_json(&pdu)))
}

/// Walks a thread's unredacted replies, newest first, over at most `limit`
/// relation rows of its root.
///
/// Rows that are missing, unrelated or redacted consume the limit, which counts
/// rows before events load. Replies load without any sender-private field.
#[implement(Service)]
pub(crate) fn thread_replies(
	&self,
	root_id: RawPduId,
	limit: usize,
) -> impl Stream<Item = Result<(PduCount, Pdu)>> + Send + '_ {
	self.walk_thread_replies(root_id, Direction::Backward, None, limit)
}

/// Walks a thread's unredacted replies in `dir` order, past `from` if given.
///
/// It reads at most `limit` relation rows of the root, as
/// [`Service::thread_replies`] does newest first.
#[implement(Service)]
fn walk_thread_replies(
	&self,
	root_id: RawPduId,
	dir: Direction,
	from: Option<PduCount>,
	limit: usize,
) -> impl Stream<Item = Result<(PduCount, Pdu)>> + Send + '_ {
	let PduId { shortroomid, count } = root_id.into();

	self.services
		.pdu_metadata
		.try_get_relations_limited(RelationQuery {
			shortroomid,
			target: count,
			from,
			dir,
			requester: None,
			limit,
		})
		.ready_try_filter(|(_, pdu)| !pdu.is_redacted())
		.ready_try_filter(|(_, pdu)| is_thread_reply(pdu))
}

/// The activity row listing a thread, read from its validity pointer.
///
/// An unlisted thread has none; a failed read is logged and also yields none.
#[implement(Service)]
async fn listed_activity(&self, root_id: RawPduId) -> Option<RawPduId> {
	self.latest_count(&root_id)
		.map_ok(|count| activity_key(root_id, count))
		.await
		.optional()
		.log_err()
		.ok()
		.flatten()
}

/// Reads a thread's validity pointer.
///
/// It holds the count of the one activity row that lists the thread.
#[implement(Service)]
async fn latest_count(&self, root_id: &RawPduId) -> Result<PduCount> {
	self.db
		.threadrootid_latestcount
		.get(root_id)
		.await
		.map_de(PduCount::from_unsigned)
}

/// The key of the activity row listing a thread at `count`.
///
/// It shares the root's room, so a room's thread list is one prefix.
pub(crate) fn activity_key(root_id: RawPduId, count: PduCount) -> RawPduId {
	let PduId { shortroomid, .. } = root_id.into();

	PduId { shortroomid, count }.into()
}

/// Whether the root's stored `m.thread` summary still counts a reply.
///
/// Returns `false` for a missing or permanently unreadable root.
#[implement(Service)]
async fn root_counts_replies(&self, root_id: &RawPduId) -> Result<bool> {
	self.rebuilt_root(root_id)
		.map_ok(|root| root.as_ref().is_some_and(counts_replies))
		.await
}

/// Stages a thread's activity row at `latest` and the validity pointer to it.
///
/// The pair is written together so the listing never sees one without the other.
#[implement(Service)]
fn activity_txn(&self, root_id: RawPduId, latest: PduCount) -> Txn {
	let activity_id = activity_key(root_id, latest);
	let latest = latest.to_be_bytes();

	Txn::insert_each_slice(&[
		(&self.db.threadactivityid_rootid, activity_id.as_bytes(), root_id.as_bytes()),
		(&self.db.threadrootid_latestcount, root_id.as_bytes(), latest.as_slice()),
	])
}

#[implement(Service)]
#[tracing::instrument(skip(self), level = "debug")]
async fn rebuild_thread_summary(&self, root_id: RawPduId) -> Result<bool> {
	let Some(pdu) = self.try_summary_root(&root_id).await? else {
		return Ok(false);
	};

	let Some(_) = thread_bundle(&pdu) else { return Ok(false) };
	let room_id: &RoomId = pdu.get("room_id").try_into()?;
	let _lock = self.services.state.mutex.lock(room_id).await;
	let Some(root) = self.try_summary_root(&root_id).await? else {
		return Ok(false);
	};

	let recount = self.recount_summary(root_id, &root).await?;

	if recount
		.as_ref()
		.is_some_and(|recount| recount.malformed_latest)
	{
		return Err!(Database(
			"Thread root {root_id:?} names a latest reply whose timeline mapping or row does \
			 not decode"
		));
	}

	if recount
		.as_ref()
		.is_some_and(|recount| recount.malformed > 0)
	{
		return Err!(Database(
			"Thread root {root_id:?} has relation keys or reply rows that do not decode"
		));
	}

	let Some(Recount { counted, stale_latest, newest, .. }) = recount.filter(Recount::changed)
	else {
		return Ok(false);
	};

	let root = set_thread_count(root, counted);
	let root = if stale_latest {
		set_thread_latest(root, newest)
	} else {
		root
	};

	self.services
		.timeline
		.replace_pdu(&root_id, &root)
		.await?;

	Ok(true)
}

/// Measures a root's stored thread summary against a recount of its replies.
///
/// A root with no summary gives `None`. A backfilled root's replies are not in
/// the relation index, so it keeps its count, and a stored latest reply that is
/// gone or redacted gives way to the newest reply. Relation keys, the replies'
/// rows, and the latest reply's mapping and row are read without trusting them,
/// so damage to any of them is reported rather than panicking or failing the
/// recount.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, root))]
pub(crate) async fn recount_summary(
	&self,
	root_id: RawPduId,
	root: &CanonicalJsonObject,
) -> Result<Option<Recount>> {
	let Some(_) = thread_bundle(root) else {
		return Ok(None);
	};

	let PduId { shortroomid, count: root_count } = root_id.into();
	let (count, newest, malformed) = self
		.services
		.pdu_metadata
		.try_get_relations_checked(shortroomid, root_count, Direction::Backward)
		.ready_try_filter(|related| {
			related
				.as_ref()
				.is_none_or(|(_, pdu)| !pdu.is_redacted() && is_thread_reply(pdu))
		})
		.ready_try_fold((0_usize, None, 0_usize), |(count, newest, malformed), related| {
			Ok(match related {
				| None => (count, newest, malformed.saturating_add(1)),
				| Some((_, pdu)) => (count.saturating_add(1), newest.or(Some(pdu)), malformed),
			})
		})
		.await?;

	let stored = thread_count(root);
	let counted = matches!(root_id.pdu_count(), PduCount::Normal(_))
		.and_then(|| UInt::try_from(count).ok())
		.or(stored);

	let latest = self.latest_reply(root).await?;
	let replace = matches!(latest, Latest::Stale);
	let newest = replace
		.then(|| newest.as_ref().and_then(thread_reply_json))
		.flatten();

	let recount = Recount {
		stored,
		counted,
		stale_latest: replace,
		newest,
		malformed,
		malformed_latest: matches!(latest, Latest::Malformed),
	};

	Ok(Some(recount))
}

/// Reads what became of a root summary's latest reply.
///
/// The reply is looked up as the timeline's event reader does, but with its
/// mapping and row decoded untrusted, so damage to either is reported rather
/// than panicking or failing.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn latest_reply(&self, root: &CanonicalJsonObject) -> Result<Latest> {
	let Some(latest) = thread_latest(root).and_then(|id| <&EventId>::try_from(id).ok()) else {
		return Ok(Latest::Current);
	};

	let reply: Result<Mapped<PduEvent>> = self
		.services
		.timeline
		.get_checked(latest)
		.or_else(|error| ready(undecodable_as(error, Mapped::Damaged)))
		.await;

	let latest = match reply.optional()? {
		| None => Latest::Stale,
		| Some(Mapped::Damaged) => Latest::Malformed,
		| Some(Mapped::Event(reply)) if reply.is_redacted() => Latest::Stale,
		| Some(Mapped::Event(_)) => Latest::Current,
	};

	Ok(latest)
}

/// Whether the root's summary needs rewriting.
///
/// The count or the latest reply disagrees with the replies the recount read.
#[implement(Recount)]
#[inline]
#[must_use]
pub(crate) fn changed(&self) -> bool { self.stale_latest || self.stored != self.counted }

fn root_id(key: &[u8]) -> Result<RawPduId> {
	RawPduId::try_from_bytes(key)
		.ok_or_else(|| err!(Database("Malformed thread root key: {key:?}")))
}

/// Adds one root's rebuild to the counts of rewritten and failed roots.
fn count_root((changed, failed): (usize, usize), rebuilt: &Result<bool>) -> (usize, usize) {
	match rebuilt {
		| Ok(rewritten) => (changed.saturating_add(usize::from(*rewritten)), failed),
		| Err(_) => (changed, failed.saturating_add(1)),
	}
}

/// Passes over a permanently unreadable event of a thread.
///
/// Its error is logged with the thread's root. A passing fault is returned, so
/// the rebuild fails and is run again.
fn passed_over<T>(root_id: &RawPduId, error: Error) -> Result<Option<T>> {
	if !error.is_transient_io() {
		error!(?root_id, %error, "Unreadable event of a thread passed over.");
	}

	unretryable_as(error, None)
}

/// Keeps a failed root's error only when the storage engine could not read it.
///
/// What is left of those is a failed scan or a passing fault. Any other failure
/// skips that root, already logged by the caller.
fn unreadable_only(error: Error) -> Result { error.is_io().then_some(error).map_or(Ok(()), Err) }

/// Whether an event may root a thread (MSC3440).
///
/// A state event receives no bundled aggregations, and an event that is itself
/// the child of a relation may not start a thread.
pub(crate) fn may_root_thread(root: &impl Event) -> bool {
	root.state_key().is_none() && !root.is_relation_child()
}

/// Whether redacting a stored event lets it root a thread it may not root now.
///
/// Redaction strips `m.relates_to`, so a relation's child that is no state event
/// becomes a root, and the replies it already has were never recorded.
pub(crate) fn roots_once_redacted(pdu: &CanonicalJsonObject) -> bool {
	// Most redacted events relate to nothing, so they skip decoding the event.
	let relates = pdu
		.get("content")
		.and_then(CanonicalJsonValue::as_object)
		.is_some_and(|content| content.contains_key("m.relates_to"));

	relates
		&& Pdu::from_value(CanonicalJsonValue::Object(pdu.clone()))
			.is_ok_and(|pdu| pdu.state_key().is_none() && pdu.is_relation_child())
}

fn is_thread_reply(pdu: &impl Event) -> bool {
	pdu.get_content()
		.is_ok_and(|content: ExtractRelatesTo| matches!(content.relates_to, Relation::Thread(_)))
}

/// Returns the thread root named by borrowed event content.
///
/// Uses the same relation shape as the timeline append path, including legacy replies.
pub(crate) fn thread_root(content: &CanonicalJsonValue) -> Option<OwnedEventId> {
	let content: ExtractRelatesTo =
		serde_json::from_value(serde_json::to_value(content).ok()?).ok()?;

	match content.relates_to {
		| Relation::Thread(thread) => Some(thread.event_id),
		| _ => None,
	}
}
