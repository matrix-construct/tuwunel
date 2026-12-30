//! The membership replay of a forced state.
//!
//! The state's member events are read, each member's transition is prepared and
//! its copies read, all before the first count. The caller then commits the
//! transitions and the room's rebuilt counts in one write, after which each
//! transition's in-memory work runs. A federated event's replay commits in the
//! event's own write, without the member the event itself names.

#[cfg(test)]
mod tests;

use std::{borrow::Borrow, ops::Deref};

use futures::{FutureExt, Stream, StreamExt, TryFutureExt, TryStreamExt, future::ready};
use ruma::{
	OwnedEventId, RoomId, UInt, UserId,
	events::{
		StateEventType, TimelineEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_core::{
	Error, Result, debug_warn, implement,
	result::NotFound,
	smallvec::SmallVec,
	utils::{
		BoolExt, IterStream, ReadyExt, TryReadyExt,
		math::ruma_from_usize_saturating,
		result::LogErr,
		stream::{BroadbandExt, TryBroadbandExt, TryWidebandExt},
	},
	warn,
};
use tuwunel_database::Txn;
use tuwunel_matrix::{Event, PduCount, PduEvent, TypeStateKey};

use super::Service;
use crate::{
	globals::Permit,
	rooms::{
		manifold::Change,
		short::ShortEventId,
		state_cache::{MembershipUpdate, Prepared, Staged, StrippedRoomState},
		state_compressor::CompressedState,
	},
};

/// A forced state's member events, read for its replay.
///
/// They are held sorted by the member each names, the order in which the replay
/// takes its users' account data locks.
pub(crate) struct Events(Vec<PduEvent>);

/// A forced state's membership transitions, prepared ahead of their write.
///
/// A replay holds one transition per member, in the order of its events. The
/// members live on the heap, in a `Vec` rather than an inline buffer, off the
/// stack of the federation path's future.
pub(crate) struct Replay<'a> {
	room_id: &'a RoomId,
	members: Vec<Member<'a>>,
}

/// One member's prepared transition, and the recorded departure whose position
/// a leave or ban keeps.
///
/// A member with a departure takes no count when staged: its transition is
/// written at the departure's position.
struct Member<'a> {
	transition: Prepared<'a>,
	departure: Option<PduCount>,
}

/// A member event's prepared transition, or none for an event the replay
/// skips.
///
/// A skipped event, whose state key or content does not parse, is not a
/// preparation error: the rest of the replay goes on.
type Replayed<'a> = Option<Member<'a>>;

/// A replay staged in a write, kept by the caller until that write commits.
///
/// Each staged member keeps its user's account data lock, which
/// [`Service::finish_replay`] releases once the write has committed.
pub(crate) struct StagedReplay<'a> {
	room_id: &'a RoomId,
	members: Vec<Staged<'a>>,

	/// Whether the room's counts were staged with the replay; the caller that
	/// recounts drops the room's cached appservice answers.
	recounted: bool,
}

/// The users whose joined standing a forced state changes, each with whether
/// the state leaves that user joined.
///
/// Push evaluates a federated event against the room's members before its
/// replay is staged, so it reads them with these changes applied. The changes
/// are held sorted by user.
#[derive(Default)]
pub(crate) struct Joins<'a>(Changes<'a>);

/// A replay usually changes joined membership for at most one user.
type Changes<'a> = SmallVec<[(&'a UserId, bool); 1]>;

/// Reads the member events among a compressed delta's added cells.
///
/// The cells replay as changes by their keys, so each key must resolve.
///
/// # Errors
///
/// A cell whose state key does not resolve, or as [`Service::replay_events`].
#[implement(Service)]
pub(crate) fn replay_added<'a>(
	&'a self,
	added: &'a CompressedState,
) -> impl Future<Output = Result<Events>> + Send + 'a {
	let changes = self
		.services
		.state_compressor
		.added_changes(added);

	self.replay_events(changes)
}

/// Reads the member events among the cells a state change adds.
///
/// A cell the change removes is not read. A readable event supplies its own
/// type. When the event read fails, the cell is skipped only if its key names a
/// non-member event type.
///
/// # Errors
///
/// Returns the stream's first error, or the first failed read of an event whose
/// cell's key names a member, so the replay cannot be complete.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn replay_events<Cells, Cell>(&self, changes: Cells) -> Result<Events>
where
	Cells: Stream<Item = Result<Cell>> + Send,
	Cell: Borrow<Change> + Send,
{
	let named = |cell: Cell| {
		let shorteventid = cell.borrow().1;

		shorteventid.map(|shorteventid| (cell, shorteventid))
	};

	let events: Vec<_> = changes
		.ready_try_filter_map(|cell| Ok(named(cell)))
		.broad_and_then(async |(cell, shorteventid)| {
			self.cell_event(&cell.borrow().0, shorteventid)
				.await
		})
		.ready_try_filter_map(|pdu| {
			Ok(pdu.filter(|pdu| *pdu.kind() == TimelineEventType::RoomMember))
		})
		.try_collect()
		.await?;

	Ok(Events(sorted_by_member(events)))
}

#[implement(Service)]
async fn cell_event(
	&self,
	key: &TypeStateKey,
	shorteventid: ShortEventId,
) -> Result<Option<PduEvent>> {
	self.event_at(shorteventid)
		.map_ok(Some)
		.or_else(|error| ready(unread_cell(key, error)))
		.await
}

#[implement(Service)]
async fn event_at(&self, shorteventid: ShortEventId) -> Result<PduEvent> {
	let event_id: OwnedEventId = self
		.services
		.short
		.get_eventid_from_short(shorteventid)
		.await?;

	self.services.timeline.get_pdu(&event_id).await
}

/// Decides a cell whose event cannot be read by the type its key names,
/// returning the read's error for a member's cell.
fn unread_cell((kind, _): &TypeStateKey, error: Error) -> Result<Option<PduEvent>> {
	if *kind == StateEventType::RoomMember {
		return Err(error);
	}

	debug_warn!(%kind, %error, "An unreadable non-member cell is not replayed.");

	Ok(None)
}

fn sorted_by_member(mut events: Vec<PduEvent>) -> Vec<PduEvent> {
	events.sort_unstable_by(|a, b| a.state_key().cmp(&b.state_key()));
	events
}

/// Prepares the transition each replayed member event carries.
///
/// Preparation takes no count; preparing a remote member may create its stub,
/// in its own write. The members' account data copies are read later, under
/// their locks. The member `skip` names is left out: the event the replay goes
/// with applies that member's transition itself, at its own count.
///
/// # Errors
///
/// Returns the first failed read a transition depends on, or a failure to
/// create a remote member's stub.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn prepare_replay<'a>(
	&self,
	room_id: &'a RoomId,
	events: &'a Events,
	skip: Option<&UserId>,
) -> Result<Replay<'a>> {
	let members = events
		.named_once()
		.filter(|pdu| skip.is_none_or(|skip| pdu.state_key() != Some(skip.as_str())))
		.try_stream()
		.wide_and_then(|pdu| self.prepare_member(room_id, pdu))
		.ready_try_filter_map(Ok)
		.try_collect()
		.await?;

	Ok(Replay { room_id, members })
}

/// Yields, in state key order, the events of the members the state names
/// exactly once.
///
/// A member named more than once yields none of its events, the first
/// included.
#[implement(Events)]
fn named_once(&self) -> impl Iterator<Item = &PduEvent> + Send {
	self.0
		.chunk_by(|a, b| a.state_key() == b.state_key())
		.filter_map(sole_event)
}

/// Keeps a member's event unless the state names that member more than once.
///
/// One write cannot hold two transitions of one user, and the second would wait
/// on the user's lock the first holds, so neither applies and the member keeps
/// the membership it had. Only damaged short IDs give a state two cells for
/// one member.
fn sole_event(run: &[PduEvent]) -> Option<&PduEvent> {
	let [pdu] = run else {
		let state_key = run.first().and_then(Event::state_key);
		let count = run.len();

		warn!(?state_key, count, "A forced state names a member more than once; not replayed.");

		return None;
	};

	Some(pdu)
}

/// Prepares the transition one replayed member event carries.
///
/// A replayed invite is judged by the sender named in its stripped state, so a
/// local invitee's row has to carry one. A leave or ban keeps a recorded
/// departure's position even when the user forgot the room; that position
/// bounds the user's history visibility, while whether a departure forgets the
/// room is decided anew. An event whose state key or content does not parse is
/// skipped rather than failing the whole replay.
#[implement(Service)]
async fn prepare_member<'a>(
	&self,
	room_id: &'a RoomId,
	pdu: &'a PduEvent,
) -> Result<Replayed<'a>> {
	let Some(user_id): Option<&UserId> = pdu
		.state_key()
		.and_then(|key| key.try_into().ok())
	else {
		return Ok(None);
	};

	let Ok(membership_event): Result<RoomMemberEventContent> = pdu.get_content() else {
		return Ok(None);
	};

	// A failed read is an error, not an absence, so it cannot move the boundary.
	let departure =
		matches!(membership_event.membership, MembershipState::Leave | MembershipState::Ban)
			.then_async(|| {
				self.services
					.state_cache
					.get_departure_count(room_id, user_id)
					.map(NotFound::present)
			})
			.map(Option::transpose)
			.map_ok(|count| count.flatten().map(PduCount::from_unsigned))
			.await?;

	let invited = membership_event.membership == MembershipState::Invite;
	let local_invite = invited && self.services.globals.user_is_local(user_id);
	let last_state = local_invite
		.then_async(|| self.replayed_invite_state(room_id, user_id, pdu))
		.map(Option::transpose)
		.map_ok(Option::flatten)
		.await?;

	let update = MembershipUpdate {
		room_id,
		user_id,
		invite_event: invited.then_some(pdu.event_id()),
		membership_event,
		sender: pdu.sender(),
		last_state,
		invite_via: None,
		update_joined_count: false,
		replaced_join: None,
		copy_push_rule: false,
		count: (),
	};

	let transition = self
		.services
		.state_cache
		.prepare_membership(update, None)
		.await?;

	Ok(Some(Member { transition, departure }))
}

/// Computes stripped state for a replayed invite, unless the row has some.
///
/// A reset reaches this before the new state is installed, so the summary built
/// here is thinner than what the invite itself stored. Returning nothing leaves
/// the stored row for `mark_as_invited` to keep. A probe that fails to read
/// the row is an error, not an absence.
#[implement(Service)]
async fn replayed_invite_state(
	&self,
	room_id: &RoomId,
	user_id: &UserId,
	pdu: &PduEvent,
) -> Result<StrippedRoomState> {
	self.services
		.state_cache
		.has_invite_state(user_id, room_id)
		.await?
		.is_false()
		.then_async(|| self.summary_stripped(pdu))
		.map(Ok)
		.await
}

/// Reads the users whose joined standing a forced state changes.
///
/// A change is a join for a member not joined, or a leave, ban, invite or knock
/// for one joined. Prepared transitions supply each replayed member's new
/// membership. The replay omits the transition of `skip`, the member its event
/// names, so that member's cell in `events` supplies it directly. An event
/// whose state key or content does not parse changes nothing, as the replay
/// skips it.
///
/// Only push uses this view. If a member's joined read fails, the error is
/// logged and push uses that member's indexed membership; the event can still
/// be accepted.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn replay_joins<'a>(
	&self,
	replay: &Replay<'a>,
	events: &'a Events,
	skip: Option<&UserId>,
) -> Joins<'a> {
	let skipped = skip
		.and_then(|skip| events.named(skip))
		.and_then(joining);

	replay
		.members
		.iter()
		.filter_map(|member| member.transition.joins())
		.chain(skipped)
		.stream()
		.broad_filter_map(|(user_id, joins)| {
			self.services
				.state_cache
				.try_is_joined(user_id, replay.room_id)
				.map(LogErr::log_err)
				.map(Result::ok)
				.map(move |joined| {
					joined.and_then(|joined| joined.ne(&joins).then_some((user_id, joins)))
				})
		})
		.collect()
		.map(sorted)
		.await
}

/// The member a member event names, and whether the event leaves it joined;
/// none for a membership the replay writes no rows for.
fn joining(pdu: &PduEvent) -> Option<(&UserId, bool)> {
	let user_id = pdu.state_key()?.try_into().ok()?;
	let content: RoomMemberEventContent = pdu.get_content().ok()?;

	match content.membership {
		| MembershipState::Join => Some((user_id, true)),
		| MembershipState::Leave
		| MembershipState::Ban
		| MembershipState::Invite
		| MembershipState::Knock => Some((user_id, false)),
		| _ => None,
	}
}

fn sorted(mut changes: Changes<'_>) -> Joins<'_> {
	changes.sort_unstable_by_key(|&(user_id, _)| user_id);
	Joins(changes)
}

/// The event naming `user_id`, when the state names that member exactly once.
///
/// The events are sorted by the member each names, so the member's run is
/// found by bisection.
#[implement(Events)]
fn named(&self, user_id: &UserId) -> Option<&PduEvent> {
	let key = Some(user_id.as_str());
	let start = self
		.0
		.partition_point(|pdu| pdu.state_key() < key);

	let end = self
		.0
		.partition_point(|pdu| pdu.state_key() <= key);

	match &self.0[start..end] {
		| [pdu] => Some(pdu),
		| _ => None,
	}
}

/// Reads the account data each prepared join of a replay copies, for the
/// members ordered before `below`, or for all of them.
///
/// Each user's copies are read under that user's lock, held until the replay's
/// write commits. The locks are taken one at a time, in the order of the
/// replay's members, ascending by user, so two holders sharing users cannot
/// deadlock; a caller taking another user's lock with them splits the pass at
/// that user. Copies already read, and a replay planning none, pass through.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn read_replay_copies<'a>(
	&self,
	Replay { room_id, members }: Replay<'a>,
	below: Option<&UserId>,
) -> Replay<'a> {
	let bound = below.map_or(members.len(), |below| {
		members.partition_point(|member| member.transition.user_id() < below)
	});

	if !members[..bound]
		.iter()
		.any(|member| member.transition.plans_copies())
	{
		return Replay { room_id, members };
	}

	let members = members
		.into_iter()
		.enumerate()
		.stream()
		.then(async |(index, Member { transition, departure })| {
			let transition = match index < bound {
				| true =>
					self.services
						.state_cache
						.read_copies(transition)
						.await,
				| false => transition,
			};

			Member { transition, departure }
		})
		.collect()
		.await;

	Replay { room_id, members }
}

/// Stages a replay's transitions into a write the caller commits, then, when
/// `recount`, the room's rebuilt counts once any member staged.
///
/// Each member takes a count in turn, unless a recorded departure gives its
/// position. The counts are read through the write, after every member's rows.
/// A caller whose write recounts after the replay, through a member transition
/// or by staging the counts itself, passes `recount` false, since that recount
/// reads the replay's rows and is the write's final view. The oldest count is
/// returned, for the caller to hold until the write commits: readers follow
/// the retired frontier, which passes no count before every older one retires,
/// so it keeps them short of all the replay's rows.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn stage_replay<'a>(
	&self,
	txn: Txn,
	Replay { room_id, members }: Replay<'a>,
	recount: bool,
) -> (Txn, StagedReplay<'a>, Option<Permit>) {
	let staged = StagedReplay {
		room_id,
		members: Vec::with_capacity(members.len()),
		recounted: false,
	};

	let (txn, staged, count) = members
		.into_iter()
		.stream()
		.fold((txn, staged, None), |acc, member| self.stage_member(acc, member))
		.await;

	let recounted = recount && !staged.members.is_empty();
	let state_cache = &self.services.state_cache;
	let txn = match recounted {
		| false => txn,
		| true => state_cache.stage_joined_count(txn, room_id).await,
	};

	(txn, StagedReplay { recounted, ..staged }, count)
}

#[implement(Service)]
async fn stage_member<'a>(
	&self,
	(txn, staged, oldest): (Txn, StagedReplay<'a>, Option<Permit>),
	Member { transition, departure }: Member<'a>,
) -> (Txn, StagedReplay<'a>, Option<Permit>) {
	let (permit, count) = match departure {
		| Some(departure) => (None, departure),
		| None => {
			let permit = self.services.globals.next_count();
			let count = PduCount::Normal(*permit);

			(Some(permit), count)
		},
	};

	let (txn, member) = self
		.services
		.state_cache
		.stage_membership(txn, transition, count)
		.await;

	(txn, staged.with(member), oldest.or(permit))
}

impl<'a> StagedReplay<'a> {
	fn with(mut self, member: Staged<'a>) -> Self {
		self.members.push(member);
		self
	}
}

/// Finishes a replay once its write commits, folding each local user it made
/// leave the room or banned into `init` with `departed`.
///
/// A replay that recounted the room drops its cached appservice answers before
/// any member finishes; when the event's own member transition recounted
/// instead, its finish drops them. A caller that staged the counts itself
/// drops them before calling this.
///
/// Each member's transition then finishes in order, releasing its account data
/// lock and completing any LiveKit update, before this returns, so cancelling
/// the caller's later work, such as the departed users' badge refreshes,
/// cannot skip a member's finish. A caller owing them nothing folds into `()`.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn finish_replay<'a, T, F>(
	&self,
	StagedReplay { room_id, members, recounted }: StagedReplay<'a>,
	init: T,
	departed: F,
) -> T
where
	T: Send,
	F: Fn(T, &'a UserId) -> T + Send,
{
	if recounted {
		self.services
			.state_cache
			.forget_appservice_answers(room_id);
	}

	members
		.into_iter()
		.stream()
		.filter_map(|member| {
			self.services
				.state_cache
				.finish_membership(member)
		})
		.ready_fold(init, departed)
		.await
}

/// Reports whether the state changes `user_id`'s joined standing, either way.
///
/// The room's members as indexed, less every user changed, then with the users
/// made joined, are its members under the state.
#[implement(Joins, generics = "<'a>", params = "<'a>")]
pub(crate) fn changes(&self, user_id: &UserId) -> bool {
	self.0
		.binary_search_by(|&(changed, _)| changed.cmp(user_id))
		.is_ok()
}

/// Returns the room's joined member count with the changes applied.
///
/// `joined` is the count as indexed before the state: each user made joined
/// adds one, and each made no longer joined takes one.
#[implement(Joins, generics = "<'a>", params = "<'a>")]
pub(crate) fn count(&self, joined: UInt) -> UInt {
	let joins = self.joined().count();
	let leaves = self.0.len().saturating_sub(joins);

	joined
		.saturating_add(ruma_from_usize_saturating(joins))
		.saturating_sub(ruma_from_usize_saturating(leaves))
}

/// Yields the users made joined who were not.
///
/// Each is borrowed for as long as the changes are, so they chain with users
/// borrowed for less.
#[implement(Joins, generics = "<'a>", params = "<'a>")]
#[inline]
pub(crate) fn joined(&self) -> impl Iterator<Item = &UserId> + Send + '_ {
	self.0
		.iter()
		.filter(|(_, joins)| *joins)
		.map(|(user_id, _)| user_id)
		.map(Deref::deref)
}

/// Yields the users the replay makes leave the room or bans, local or not.
///
/// A local one's badge no longer counts the room. Each is borrowed for as long
/// as the replay is, so they chain with users borrowed for less.
#[implement(Replay, generics = "<'a>", params = "<'a>")]
pub(crate) fn departed(&self) -> impl Iterator<Item = &UserId> + Send + '_ {
	self.members
		.iter()
		.filter_map(|member| member.transition.departed())
}
