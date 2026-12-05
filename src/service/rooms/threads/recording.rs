//! Stages a thread's summary, participants and listing in one write.
//!
//! A reply's arrival and a root's adoption record replies alike, so adopting a
//! root's standing replies oldest first leaves what their arrivals would have.

use std::{
	borrow::Cow,
	collections::BTreeMap,
	mem::replace,
	ops::ControlFlow::{Break, Continue},
};

use futures::TryFutureExt;
use ruma::{CanonicalJsonObject, CanonicalJsonValue, RoomId, UInt, UserId, api::Direction, uint};
use tuwunel_core::{
	Result, err, implement,
	itertools::Either::{Left, Right},
	smallvec::{SmallVec, smallvec},
	utils::{BoolExt, stream::TryReadyExt},
};
use tuwunel_database::{Handle, Txn};
use tuwunel_matrix::{
	Event,
	pdu::{PduCount, RawPduId},
};

use super::{
	Service, activity_key, participants,
	summary::{remove_thread_bundle, thread_bundle, update_thread_bundle},
};

/// A sender's user ID as a participant row holds it.
///
/// Senders are compared as the row's bytes, so a stored row is matched without
/// decoding its users.
type Name<'a> = Cow<'a, [u8]>;

/// Marks of the senders a stored participant row lists, by position.
///
/// A sender the row lists twice counts once toward its listing every sender.
type Marks = SmallVec<[bool; 8]>;

/// A thread's root, participants and listing as recording replies leaves
/// them.
///
/// Only the most recent reply with a normal count lists the thread, since an
/// activity row behind the pointer is dead.
pub(crate) struct Recording<'a> {
	root_id: RawPduId,
	root: CanonicalJsonObject,

	/// The participant row as stored, read once a reply is recorded; none when
	/// absent or unreadable.
	stored: Option<Handle<'a>>,

	senders: Senders<'a>,

	/// The recorded replies, which the root's summary counts.
	replies: UInt,

	/// The count of the most recent recorded reply with a normal count, which
	/// lists the thread.
	listed: Option<PduCount>,

	/// The root's summary changed.
	rewritten: bool,
}

/// The distinct senders of the recorded replies, each at the position it was
/// first seen at.
///
/// The first is held inline, as a single reply records one sender. The rest
/// are indexed by name, each with its position after the first.
#[derive(Default)]
struct Senders<'a> {
	first: Option<Name<'a>>,
	rest: BTreeMap<Name<'a>, usize>,
}

/// Records the standing replies of a root its redaction let root a thread.
///
/// While the root was a relation's child its replies were accepted but not
/// recorded, so any summary its row `json` holds is dropped and each standing
/// reply is recorded again, the newest as the latest. A root that cannot root
/// a thread (`roots` false) records no reply, though its summary is still
/// dropped. The walk reads every relation row of the root, and nothing is
/// staged until it has, so a failed read leaves the root as it was.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, json))]
pub(crate) async fn adoption(
	&self,
	root_id: RawPduId,
	json: CanonicalJsonObject,
	roots: bool,
) -> Result<Recording<'_>> {
	// An earlier server's summary, or one the redaction's own thread relation
	// started, would count its replies a second time.
	let rewritten = thread_bundle(&json).is_some();
	let recording = new_recording(root_id, remove_thread_bundle(json), rewritten);

	if !roots {
		return Ok(recording);
	}

	let (recording, latest) = self
		.walk_thread_replies(root_id, Direction::Forward, None, usize::MAX)
		.ready_try_fold((recording, None), |(recording, _), (count, reply)| {
			let recording = recording.walked(count, reply.sender());

			Ok((recording, Some(reply)))
		})
		.await?;

	let Some(latest) = latest else {
		return Ok(recording);
	};

	let recording = recording.summarized(&latest);
	let recording = self.with_participants(recording).await;

	Ok(recording)
}

/// Reads what recording a reply needs, before the reply's count is taken.
///
/// `root_id` is the lookup of the thread's root. An ineligible root, as
/// `add_to_thread` describes, gives `None`; a failed lookup, or a root whose row
/// cannot be read, is an error. The caller holds both room locks from the
/// lookup through the reply's commit: the state lock, as every writer of a
/// root's summary, participants and listing does, and the insert lock, under
/// which a backfill places a root and a purge deletes one. A reply naming
/// itself as its root is the caller's to skip: its row is not committed yet,
/// and replying makes it a relation's child.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(crate) async fn thread_reply<E: Event>(
	&self,
	root_id: Result<RawPduId>,
	event: &E,
) -> Result<Option<Recording<'_>>> {
	let root_id = root_id
		.map_err(|e| err!(Request(InvalidParam("Invalid event_id in thread message: {e:?}"))))?;

	let root = self
		.services
		.timeline
		.get_pdu_json_from_id(&root_id)
		.map_err(|e| err!(Request(InvalidParam("Thread root not found: {e:?}"))))
		.await?;

	if !may_root_in(&root, event.room_id()) {
		return Ok(None);
	}

	let recording = self.reply_recording(root_id, root).await;

	Ok(Some(recording))
}

/// Whether the stored row `root` may root a thread in `room_id`.
///
/// The row's form of `may_root_thread`, for a root read to be rewritten, so the
/// event is not decoded. To agree with `is_relation_child`, it requires object
/// content whose `m.relates_to` is absent, null, or an object whose `rel_type`
/// is absent or null.
pub(super) fn may_root_in(root: &CanonicalJsonObject, room_id: &RoomId) -> bool {
	let in_room = root
		.get("room_id")
		.and_then(CanonicalJsonValue::as_str)
		.is_some_and(|room| room == room_id.as_str());

	let state = root
		.get("state_key")
		.is_some_and(|key| !matches!(key, CanonicalJsonValue::Null));

	if !in_room || state {
		return false;
	}

	root.get("content")
		.and_then(CanonicalJsonValue::as_object)
		.is_some_and(|content| {
			content
				.get("m.relates_to")
				.is_none_or(names_no_rel_type)
		})
}

fn names_no_rel_type(relation: &CanonicalJsonValue) -> bool {
	match relation {
		| CanonicalJsonValue::Null => true,
		| CanonicalJsonValue::Object(relation) => relation
			.get("rel_type")
			.is_none_or(|rel_type| matches!(rel_type, CanonicalJsonValue::Null)),
		| _ => false,
	}
}

/// Starts recording a reply to the root at `root_id`, its row `root`, with the
/// participants the root has stored.
///
/// A reply always records its sender, so the participants are read now, before
/// the reply's count is taken.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn reply_recording(
	&self,
	root_id: RawPduId,
	root: CanonicalJsonObject,
) -> Recording<'_> {
	let stored = self.db.threadid_userids.get(&root_id).await.ok();

	Recording {
		stored,
		..new_recording(root_id, root, false)
	}
}

/// Stages the reply at `count`, using the recording `thread_reply` prepared,
/// into `txn`.
///
/// The reply's append commits it with the reply's row.
#[implement(Service)]
pub(crate) fn stage_reply<'a, E: Event>(
	&self,
	mut txn: Txn,
	recording: Recording<'a>,
	count: PduCount,
	reply: &'a E,
) -> Txn {
	self.stage_recording(&mut txn, recording.replied(count, reply));
	txn
}

/// Starts recording replies to the root at `root_id`, its row `root`.
///
/// `rewritten` says whether the row already differs from the stored one.
fn new_recording<'a>(
	root_id: RawPduId,
	root: CanonicalJsonObject,
	rewritten: bool,
) -> Recording<'a> {
	Recording {
		root_id,
		root,
		stored: None,
		senders: Senders::default(),
		replies: uint!(0),
		listed: None,
		rewritten,
	}
}

/// Records an arriving reply at `count` as its root's latest.
///
/// The recording borrows the reply's sender, so the reply outlives it until the
/// caller stages it.
#[implement(Recording, generics = "<'a>", params = "<'a>")]
pub(super) fn replied<E: Event>(self, count: PduCount, reply: &'a E) -> Self {
	self.recorded(count, reply.sender())
		.summarized(reply)
}

/// Records a walked reply at `count`, owning its sender when it is new.
///
/// The walk drops each reply as it moves on, so a sender kept must be owned.
#[implement(Recording, generics = "<'a>", params = "<'a>")]
fn walked(self, count: PduCount, sender: &UserId) -> Self {
	self.noted(count, sender.as_bytes(), |name| Cow::Owned(name.to_vec()))
}

/// Records an arriving reply at `count`, borrowing its sender.
///
/// The arriving event outlives the recording, which its caller stages before
/// returning.
#[implement(Recording, generics = "<'a>", params = "<'a>")]
fn recorded(self, count: PduCount, sender: &'a UserId) -> Self {
	self.noted(count, sender.as_bytes(), Cow::Borrowed)
}

/// Notes a reply's sender and position, as its arrival does.
///
/// A reply with a normal count lists the thread at itself; `keep` holds a
/// sender not seen before.
#[implement(Recording, generics = "<'a>", params = "<'a>")]
fn noted<'s, K>(self, count: PduCount, sender: &'s [u8], keep: K) -> Self
where
	K: FnOnce(&'s [u8]) -> Name<'a>,
{
	let normal = matches!(count, PduCount::Normal(_));

	Self {
		senders: self.senders.with(sender, keep),
		replies: self.replies.saturating_add(uint!(1)),
		listed: normal.then_some(count).or(self.listed),
		..self
	}
}

/// Adds `sender` unless already seen.
///
/// `keep` runs only for a sender not seen before, so a walked reply copies
/// only a new sender.
#[implement(Senders, generics = "<'a>", params = "<'a>")]
fn with<'s, K>(mut self, sender: &'s [u8], keep: K) -> Self
where
	K: FnOnce(&'s [u8]) -> Name<'a>,
{
	if self.position(sender).is_some() {
		return self;
	}

	match &self.first {
		| None => self.first = Some(keep(sender)),
		| Some(_) => {
			let at = self.rest.len();

			self.rest.insert(keep(sender), at);
		},
	}

	self
}

/// Counts the recorded replies on the root's summary, `latest` the newest.
///
/// The summary is built once, however many replies were recorded; a root whose
/// `unsigned` is not an object keeps its row.
#[implement(Recording, params = "<'_>")]
fn summarized<E: Event>(mut self, latest: &E) -> Self {
	let unsigned = self
		.root
		.entry("unsigned".into())
		.or_insert_with(|| CanonicalJsonValue::Object(BTreeMap::default()));

	if let CanonicalJsonValue::Object(unsigned) = unsigned {
		update_thread_bundle(unsigned, latest, self.replies);
		self.rewritten = true;
	}

	self
}

/// Reads the stored participant row a recording's senders are set against.
///
/// A recording without a reply leaves the participants alone, so it reads
/// nothing.
#[implement(Service)]
#[tracing::instrument(level = "trace", skip_all)]
async fn with_participants<'a>(&'a self, recording: Recording<'a>) -> Recording<'a> {
	let stored = recording
		.senders
		.first
		.is_some()
		.then_async(|| self.db.threadid_userids.get(&recording.root_id))
		.await
		.and_then(Result::ok);

	Recording { stored, ..recording }
}

/// Builds the write of one recording, which the caller executes.
///
/// A caller committing other rows with it stages it in that write through
/// [`stage_recording`](Service::stage_recording) instead.
#[implement(Service)]
pub(super) fn recording_txn(&self, recording: Recording<'_>) -> Txn {
	let mut txn = self.services.db.txn();

	self.stage_recording(&mut txn, recording);
	txn
}

/// Stages the recording's participant, listing and summary updates in the
/// caller's write.
///
/// An adoption commits them in the batch that deletes its root's records.
#[implement(Service)]
pub(crate) fn stage_recording(&self, txn: &mut Txn, recording: Recording<'_>) {
	let Recording {
		root_id,
		root,
		stored,
		senders,
		listed,
		rewritten,
		..
	} = recording;

	let root_sender = || {
		root.get("sender")
			.and_then(CanonicalJsonValue::as_str)
			.map(str::as_bytes)
	};

	if let Some(users) = joined(stored.as_deref(), root_sender, &senders) {
		self.update_participants(txn, &root_id, users);
	}

	if let Some(count) = listed {
		let reply_id = activity_key(root_id, count);

		txn.insert_raw(&self.db.threadactivityid_rootid, reply_id, root_id);
		txn.insert_raw(&self.db.threadrootid_latestcount, root_id, count.to_be_bytes());
	}

	if rewritten {
		self.services
			.timeline
			.stage_replace_pdu(txn, &root_id, &root);
	}
}

/// Returns the participants to write when a recorded sender joins the thread.
///
/// With a stored row, the list changes only when a sender is missing from it.
/// Without a readable row, every sender joins after the root's sender, read
/// only then, who starts the list. Repeats are dropped as the list is written.
fn joined<'a, R>(
	stored: Option<&'a [u8]>,
	root_sender: R,
	senders: &'a Senders<'_>,
) -> Option<impl Iterator<Item = &'a [u8]>>
where
	R: FnOnce() -> Option<&'a [u8]>,
{
	let joins = match (stored, senders.first.as_deref()) {
		| (_, None) => false,
		| (None, Some(_)) => true,
		| (Some(row), Some(first)) if senders.rest.is_empty() =>
			!participants(row).any(|user| user == first),
		| (Some(row), Some(_)) => !senders.listed_in(row),
	};

	joins.then(|| {
		let head = stored
			.map(|row| Left(participants(row)))
			.unwrap_or_else(|| Right(root_sender().into_iter()));

		head.chain(senders.ordered())
	})
}

/// Whether the stored participant `row` lists every sender.
///
/// One pass over the row marks each sender it lists, ending once all are.
#[implement(Senders, params = "<'_>")]
fn listed_in(&self, row: &[u8]) -> bool {
	let marks: Marks = smallvec![false; self.rest.len().saturating_add(1)];
	let unmarked = marks.len();
	let mark = |(mut marks, unmarked): (Marks, usize), at: usize| {
		let was_marked = replace(&mut marks[at], true);
		let unmarked = unmarked.saturating_sub(usize::from(!was_marked));

		match unmarked {
			| 0 => Break(()),
			| _ => Continue((marks, unmarked)),
		}
	};

	participants(row)
		.filter_map(|user| self.position(user))
		.try_fold((marks, unmarked), mark)
		.is_break()
}

/// Returns the position `user` was first seen at, when it is a sender.
///
/// The first sender is at position zero; `rest` holds each later sender's
/// offset after it.
#[implement(Senders, params = "<'_>")]
fn position(&self, user: &[u8]) -> Option<usize> {
	match self.first.as_deref() {
		| Some(first) if first == user => Some(0),
		| _ => self.rest.get(user).map(|at| at.saturating_add(1)),
	}
}

/// The senders in the order first seen.
///
/// New participants are appended to the stored row in this order.
#[implement(Senders, params = "<'_>")]
fn ordered(&self) -> impl Iterator<Item = &[u8]> {
	self.first
		.as_deref()
		.into_iter()
		.chain(self.later())
}

/// The senders after the first, put back in first-seen order.
///
/// Each holds a distinct offset below their number, so one pass places each at
/// its own.
#[implement(Senders, params = "<'_>")]
fn later(&self) -> impl Iterator<Item = &[u8]> {
	let mut later: Vec<&[u8]> = vec![&[][..]; self.rest.len()];

	for (name, &at) in &self.rest {
		later[at] = name.as_ref();
	}

	later.into_iter()
}
