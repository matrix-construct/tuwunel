//! The membership replay of a forced state.
//!
//! The state's member events are read, each member's transition is prepared and
//! its copies read, all before the first count. The caller then commits the
//! transitions and the room's rebuilt counts in one write, after which each
//! transition's in-memory work runs.

#[cfg(test)]
mod tests;

use futures::{FutureExt, StreamExt, TryFutureExt, TryStreamExt};
use ruma::{
	OwnedEventId, RoomId, UserId,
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
		BoolExt, IterStream, TryReadyExt,
		stream::{TryBroadbandExt, TryWidebandExt},
	},
	warn,
};
use tuwunel_database::Txn;
use tuwunel_matrix::{Event, PduCount, PduEvent};

use super::Service;
use crate::{
	globals::Permit,
	rooms::{
		short::{ShortEventId, ShortStateKey},
		state_cache::{MembershipUpdate, Prepared, Staged, StrippedRoomState},
		state_compressor::{CompressedState, CompressedStateEvent, parse_compressed_state_event},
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
/// Only the oldest of the replay's counts is held, since none retires before
/// it does.
pub(crate) struct StagedReplay<'a> {
	room_id: &'a RoomId,
	count: Option<Permit>,
	members: Vec<Staged<'a>>,
}

/// Local users a replay made leave the room or banned.
///
/// A replay usually departs nobody, and rarely more than one.
type Departed<'a> = SmallVec<[&'a UserId; 1]>;

/// Reads the member events among a forced state's added cells.
///
/// A readable event supplies its own type. When the event read fails, the cell
/// is skipped only if its short state key names a non-member event type.
///
/// # Errors
///
/// Returns the first failed read of a cell that may be a member's, one whose
/// state key names a member event or cannot be read either, so the replay
/// cannot be complete.
#[implement(Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		added = added.len(),
	),
)]
pub(crate) async fn replay_events(&self, added: &CompressedState) -> Result<Events> {
	let events: Vec<_> = added
		.iter()
		.copied()
		.try_stream()
		.broad_and_then(|cell| self.cell_event(cell))
		.ready_try_filter_map(|pdu| {
			Ok(pdu.filter(|pdu| *pdu.kind() == TimelineEventType::RoomMember))
		})
		.try_collect()
		.await?;

	Ok(Events(sorted_by_member(events)))
}

#[implement(Service)]
async fn cell_event(&self, cell: CompressedStateEvent) -> Result<Option<PduEvent>> {
	let (shortstatekey, shorteventid) = parse_compressed_state_event(cell);

	match self.event_at(shorteventid).await {
		| Ok(pdu) => Ok(Some(pdu)),
		| Err(error) => self.unread_cell(shortstatekey, error).await,
	}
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

/// Decides an unreadable cell by its state key, returning the event's read
/// error for a member's cell or one whose state key cannot be read either.
///
/// A cell whose state key cannot be read may be a member's too, so the error
/// kept is the event read's, the one that leaves the replay incomplete.
#[implement(Service)]
async fn unread_cell(
	&self,
	shortstatekey: ShortStateKey,
	error: Error,
) -> Result<Option<PduEvent>> {
	let Ok((kind, _)) = self
		.services
		.short
		.get_statekey_from_short(shortstatekey)
		.await
	else {
		return Err(error);
	};

	if kind == StateEventType::RoomMember {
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
/// their locks.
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
) -> Result<Replay<'a>> {
	let members = events
		.named_once()
		.try_stream()
		.wide_and_then(|pdu| self.prepare_member(room_id, pdu))
		.ready_try_filter_map(Ok)
		.try_collect()
		.await?;

	Ok(Replay { room_id, members })
}

impl Events {
	/// Yields, in state key order, the events of the members the state names
	/// exactly once.
	///
	/// A member named more than once yields none of its events, the first
	/// included.
	fn named_once(&self) -> impl Iterator<Item = &PduEvent> + Send {
		self.0
			.chunk_by(|a, b| a.state_key() == b.state_key())
			.filter_map(sole_event)
	}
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

	let transition = self
		.services
		.state_cache
		.prepare_membership(MembershipUpdate {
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
		})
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

impl Replay<'_> {
	/// Whether the replay has no member to stage.
	///
	/// An empty replay lets the caller skip opening a write.
	#[inline]
	pub(crate) fn is_empty(&self) -> bool { self.members.is_empty() }
}

/// Reads the account data each prepared join of a replay copies.
///
/// Each user's copies are read under that user's lock, held until the replay's
/// write commits. The locks are taken one at a time, in the order of the
/// replay's members, so two replays sharing users cannot deadlock. A replay
/// planning no copies passes through.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn read_replay_copies<'a>(
	&self,
	Replay { room_id, members }: Replay<'a>,
) -> Replay<'a> {
	if !members
		.iter()
		.any(|member| member.transition.plans_copies())
	{
		return Replay { room_id, members };
	}

	let members = members
		.into_iter()
		.stream()
		.then(async |Member { transition, departure }| {
			let transition = self
				.services
				.state_cache
				.read_copies(transition)
				.await;

			Member { transition, departure }
		})
		.collect()
		.await;

	Replay { room_id, members }
}

/// Stages a replay's transitions into a write the caller commits, then the
/// room's rebuilt counts once any member staged.
///
/// Each member takes a count in turn, unless a recorded departure gives its
/// position. The counts are read through the write, after every member's rows.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn stage_replay<'a>(
	&self,
	txn: Txn,
	Replay { room_id, members }: Replay<'a>,
) -> (Txn, StagedReplay<'a>) {
	let staged = StagedReplay {
		room_id,
		count: None,
		members: Vec::with_capacity(members.len()),
	};

	let (txn, staged) = members
		.into_iter()
		.stream()
		.fold((txn, staged), |acc, member| self.stage_member(acc, member))
		.await;

	let state_cache = &self.services.state_cache;
	let txn = match staged.members.is_empty() {
		| true => txn,
		| false => state_cache.stage_joined_count(txn, room_id).await,
	};

	(txn, staged)
}

#[implement(Service)]
async fn stage_member<'a>(
	&self,
	(txn, staged): (Txn, StagedReplay<'a>),
	Member { transition, departure }: Member<'a>,
) -> (Txn, StagedReplay<'a>) {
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

	(txn, staged.with(member, permit))
}

impl<'a> StagedReplay<'a> {
	/// Adds a staged member, keeping the oldest count; a later one is dropped.
	///
	/// Readers follow the retired frontier, which passes no count before every
	/// older one retires, so holding the oldest keeps them short of all the
	/// replay's rows until its write commits.
	fn with(mut self, member: Staged<'a>, count: Option<Permit>) -> Self {
		self.members.push(member);
		self.count = self.count.or(count);
		self
	}
}

/// Finishes a replay once its write commits, returning the local users it made
/// leave the room or banned, whose badges no longer count the room.
///
/// Any count the replay held retires, and a rebuilt room drops its cached
/// appservice answers, before any member finishes. Each member's transition
/// then finishes in order, releasing its account data lock and completing any
/// LiveKit update before the caller's badge refreshes begin, so cancelling a
/// refresh cannot skip a later member's finish.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn finish_replay<'a>(
	&self,
	StagedReplay { room_id, count, members }: StagedReplay<'a>,
) -> impl Iterator<Item = &'a UserId> + Send {
	drop(count);

	if !members.is_empty() {
		self.services
			.state_cache
			.forget_appservice_answers(room_id);
	}

	let departed: Departed<'a> = members
		.into_iter()
		.stream()
		.filter_map(|member| {
			self.services
				.state_cache
				.finish_membership(member)
		})
		.collect()
		.await;

	departed.into_iter()
}
