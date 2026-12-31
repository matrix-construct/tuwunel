//! A member event's transition through its append.
//!
//! The transition is prepared before the append takes the room's insert lock,
//! its account data copies are read before the event's count, and it is staged
//! in the event's write. Once the event commits, its in-memory work runs.

use ruma::{
	OwnedEventId, UserId,
	events::{
		TimelineEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_core::{Result, implement};
use tuwunel_database::Txn;
use tuwunel_matrix::{
	event::Event,
	pdu::{PduCount, PduEvent},
	room::state::resolution::StateMap,
};

use super::{ReplacedJoin, copies_push_rule};
use crate::rooms::state_cache::{MembershipUpdate, Prepared, Staged};

/// A member event's transition at one stage of its append.
///
/// An invite's invitee rides along through staging, since auto-accept weighs
/// the invite only once the event commits.
pub(super) struct Member<'a, Transition> {
	transition: Transition,
	invite: Option<Invitee<'a>>,
}

/// A member event's transition prepared, before its copies or staging.
///
/// Preparation reads the room before the insert lock and the event's count, so
/// no other append waits on those reads.
pub(super) type PreparedMember<'a> = Member<'a, Prepared<'a>>;

/// A member event's transition staged in the event's write.
///
/// What remains runs in memory once the write commits, in `finish_member`.
pub(super) type StagedMember<'a> = Member<'a, Staged<'a>>;

/// The user an invite names.
///
/// `direct` carries the invite's `is_direct`, which auto-accept may require.
struct Invitee<'a> {
	user_id: &'a UserId,
	direct: bool,
}

/// Prepares the membership transition an `m.room.member` event carries, ahead
/// of the event's write.
///
/// The cache is written from the event rather than off the resolved state, so
/// that a user who is invited or knocked and leaves at once still leaves the
/// earlier event on record for auth. A join that replaced the same user's join
/// is a profile change, which keeps the user's recorded join position. The
/// reads see the membership before the event; a remote member's stub is
/// created here, in its own write. A join's predecessor is read from the
/// create event in `at`, else in the room's current state.
///
/// # Errors
///
/// Returns an error if the member content does not decode, a read the
/// transition depends on fails, or a remote member's stub cannot be created.
#[implement(super::super::Service)]
pub(super) async fn prepare_member<'a>(
	&self,
	pdu: &'a PduEvent,
	replaced_join: ReplacedJoin,
	at: Option<&StateMap<OwnedEventId>>,
) -> Result<Option<PreparedMember<'a>>> {
	let Some(state_key) = pdu
		.kind()
		.eq(&TimelineEventType::RoomMember)
		.then(|| pdu.state_key())
		.flatten()
	else {
		return Ok(None);
	};

	let user_id: &UserId = state_key
		.try_into()
		.expect("This state_key was previously validated");

	let content: RoomMemberEventContent = pdu.get_content()?;
	let invite = content
		.membership
		.eq(&MembershipState::Invite)
		.then_some(Invitee { user_id, direct: content.is_direct });

	let copy_push_rule = copies_push_rule(&content.membership, replaced_join);
	let last_state = match content.membership {
		| MembershipState::Invite | MembershipState::Knock => self
			.services
			.state
			.summary_stripped(pdu)
			.await
			.into(),
		| _ => None,
	};

	let update = MembershipUpdate {
		room_id: pdu.room_id(),
		user_id,
		membership_event: content,
		sender: pdu.sender(),
		last_state,
		invite_via: None,
		invite_event: invite.is_some().then_some(pdu.event_id()),
		update_joined_count: true,
		replaced_join: replaced_join.flatten(),
		copy_push_rule,
		count: (),
	};

	let transition = self
		.services
		.state_cache
		.prepare_membership(update, at)
		.await?;

	Ok(Some(Member { transition, invite }))
}

/// Reads what a prepared member event copies from the room's predecessor.
///
/// The reads run under the user's account data lock, which the transition holds
/// through the event's commit, so no other write to that account data lands
/// between them and it.
#[implement(super::super::Service)]
pub(super) async fn read_member_copies<'a>(
	&self,
	Member { transition, invite }: PreparedMember<'a>,
) -> PreparedMember<'a> {
	let transition = self
		.services
		.state_cache
		.read_copies(transition)
		.await;

	Member { transition, invite }
}

/// Stages a prepared member event's transition in the event's write, at its
/// count.
///
/// The room's counts and servers are read through the write, so they include
/// the transition.
#[implement(super::super::Service)]
pub(super) async fn stage_member<'a>(
	&self,
	txn: Txn,
	member: Option<PreparedMember<'a>>,
	count: PduCount,
) -> (Txn, Option<StagedMember<'a>>) {
	let Some(Member { transition, invite }) = member else {
		return (txn, None);
	};

	let (txn, transition) = self
		.services
		.state_cache
		.stage_membership(txn, transition, count)
		.await;

	(txn, Some(Member { transition, invite }))
}

/// Finishes a member event's transition once the event has committed.
///
/// The room's cached appservice answers are cleared and a departure updates
/// LiveKit, then an invite, its row committed, is weighed for auto-accept.
#[implement(super::super::Service)]
pub(super) async fn finish_member(
	&self,
	pdu: &PduEvent,
	Member { transition, invite }: StagedMember<'_>,
) {
	// The event's push staged the badge of a local user it removed.
	self.services
		.state_cache
		.finish_membership(transition)
		.await;

	if let Some(Invitee { user_id, direct }) = invite {
		self.services
			.membership
			.auto_accept(pdu.room_id(), user_id, pdu.sender(), direct);
	}
}

/// The member the event makes leave the room or bans, if any.
///
/// Push evaluation takes it before the count, since a member removed by
/// someone else is owed a badge that the sender's own is not.
#[implement(PreparedMember, generics = "<'a>", params = "<'a>")]
#[inline]
pub(super) fn departed(&self) -> Option<&'a UserId> { self.transition.departed() }

#[implement(PreparedMember, generics = "<'a>", params = "<'a>")]
#[inline]
pub(super) fn user_id(&self) -> &'a UserId { self.transition.user_id() }
