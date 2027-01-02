//! Installing the room state an appended event carries.
//!
//! A bare event installs nothing. A local event's state, an accepted federated
//! event's states and membership replay, and a remote join's, are staged in the
//! event's own write, ahead of its count. Whichever moves the room's state
//! stages the room's state pointer with it.

use ruma::{EventId, OwnedEventId, UserId};
use tuwunel_core::{Result, boxed, implement, utils::OptionExt};
use tuwunel_database::{Database, Txn};
use tuwunel_matrix::{Event, PduEvent, room::state::resolution::StateMap};

use super::{IncomingState, Install, JoinState, PreparedMember, RoomMutexGuard, StateAfter};
use crate::{
	globals::Permit,
	rooms::{
		short::{ShortRoomId, ShortStateHash},
		state::{JoinedState, Joins, Replay, StagedReplay, StagedState},
	},
};

/// The event and room that staging an install's state needs.
///
/// `member_recounts` tells that the event's own member transition, staged later
/// in the write, rebuilds the room's counts, so the replay leaves them.
#[derive(Clone, Copy)]
pub(super) struct Installing<'a> {
	pub(super) member_recounts: bool,
	pub(super) shortroomid: ShortRoomId,
	pub(super) pdu: &'a PduEvent,

	/// The room's state lock, held until the write commits.
	pub(super) state_lock: &'a RoomMutexGuard,
}

/// The room state an event's write installs, as staged.
///
/// The caller keeps it until the write commits, then finishes the replay and
/// drops the count.
pub(super) struct Installed<'a> {
	/// The oldest count the install took: that of the room's new state, else of
	/// the state before a federated event, else the replay's first.
	pub(super) count: Option<Permit>,

	/// The membership replay staged with the event.
	pub(super) replay: Option<StagedReplay<'a>>,

	/// The room's state once the write commits, when the install names it: the
	/// version it staged, or the state it kept.
	pub(super) state: Option<ShortStateHash>,
}

/// Reads the account data a member event and its install's replay copy, under
/// each user's lock, held until the event's write commits.
///
/// The locks are taken in ascending user order: the replay's users ordered
/// before the event's member, then the member's, then the rest. The replay
/// leaves out the event's member, so no user's lock is taken twice.
#[implement(super::super::Service)]
// size firewall
#[boxed(debug)]
pub(super) async fn read_copies<'a>(
	&'a self,
	install: Install<'a>,
	member: Option<PreparedMember<'a>>,
) -> (Install<'a>, Option<PreparedMember<'a>>) {
	let Some(member) = member else {
		return (self.read_install_copies(install, None).await, None);
	};

	let install = self
		.read_install_copies(install, Some(member.user_id()))
		.await;

	let member = self.read_member_copies(member).await;
	let install = self.read_install_copies(install, None).await;

	(install, Some(member))
}

#[implement(super::super::Service)]
async fn read_install_copies<'a>(
	&self,
	install: Install<'a>,
	below: Option<&UserId>,
) -> Install<'a> {
	match install {
		| install @ (Install::Bare | Install::Local(_)) => install,
		| Install::Join(join) => Install::Join(self.read_join_copies(join, below).await),
		| Install::Incoming(incoming) => {
			let state = &self.services.state;
			let replay = incoming
				.replay
				.map_async(|replay| state.read_replay_copies(replay, below))
				.await;

			Install::Incoming(IncomingState { replay, ..incoming })
		},
	}
}

#[implement(super::super::Service)]
async fn read_join_copies<'a>(
	&self,
	mut join: Box<JoinState<'a>>,
	below: Option<&UserId>,
) -> Box<JoinState<'a>> {
	join.replay = self
		.services
		.state
		.read_replay_copies(join.replay, below)
		.await;

	join
}

/// Stages a local event's state, an accepted federated event's, or a remote
/// join's, in the event's write; a bare event stages nothing.
///
/// A new room state takes its count here, ahead of a federated event's or a
/// remote join's membership replay. A promoted federated event also has its
/// soft-fail markers deleted. The replay rebuilds the room's counts unless
/// `member_recounts`, when the event's own member transition, staged later in the
/// write, rebuilds them over the replay's rows. A remote join also removes the
/// room's stored version, since the state it replaces can hold another create
/// event.
///
/// # Errors
///
/// State the room refuses, or a failed read of what it is staged over, before
/// the event's count is taken; the caller drops the write.
#[implement(super::super::Service)]
// size firewall
#[boxed(debug)]
pub(super) async fn stage_install<'a>(
	&'a self,
	txn: Txn,
	install: Install<'a>,
	installing: Installing<'a>,
) -> Result<(Txn, Installed<'a>)> {
	let Installing { pdu, state_lock, .. } = installing;

	match install {
		| Install::Incoming(state) => self.stage_incoming(txn, state, installing).await,
		| Install::Bare => {
			let installed = Installed { count: None, replay: None, state: None };

			Ok((txn, installed))
		},
		| Install::Join(join) => {
			// Push's view is spent; the staging's await carries only its inputs.
			let JoinState { joined, replay, joins, .. } = *join;

			drop(joins);

			let txn = self
				.services
				.state
				.stage_version_removal(txn, pdu.room_id());

			self.stage_join(txn, joined, replay, installing)
				.await
		},
		| Install::Local(state) => {
			let (txn, StagedState { shortstatehash, count }) = self
				.services
				.state
				.stage_local_state(txn, pdu.room_id(), state, state_lock)
				.await?;

			let installed = Installed {
				count,
				replay: None,
				state: Some(shortstatehash),
			};

			Ok((txn, installed))
		},
	}
}

/// Stages an accepted federated event's states: the room's next state with its
/// pointer, then the state before the event, then the membership replay, then
/// the event's association.
///
/// The oldest count among them is kept for the caller to hold through the
/// commit. A younger one may retire at once: while the oldest is held, no sync
/// advances past either's rows.
#[implement(super::super::Service)]
async fn stage_incoming<'a>(
	&'a self,
	txn: Txn,
	IncomingState {
		shorteventid,
		before,
		after,
		replay,
		promoted,
		..
	}: IncomingState<'a>,
	Installing {
		member_recounts,
		shortroomid,
		pdu,
		state_lock,
	}: Installing<'a>,
) -> Result<(Txn, Installed<'a>)> {
	let (state, manifold) = (&self.services.state, &self.services.manifold);
	let (txn, installed, after, after_count) = match after {
		| None => (txn, None, None, None),
		| Some(StateAfter { state, recorded }) => {
			let (txn, installed, count) = manifold
				.stage_prepared(txn, pdu.room_id(), state, state_lock)
				.await?;

			(txn, Some(installed), recorded.then_some(installed), count)
		},
	};

	let (txn, before, before_count) = manifold.stage_before_state(txn, before);
	let (txn, replay, replay_count) = match replay {
		| None => (txn, None, None),
		| Some(replay) => {
			let (txn, staged, count) = state
				.stage_replay(txn, replay, !member_recounts)
				.await;

			(txn, Some(staged), count)
		},
	};

	let txn = state.stage_event_state(txn, shorteventid, before, after);
	let txn = match promoted {
		| true => self.stage_promotion(txn, shortroomid, pdu.event_id()),
		| false => txn,
	};

	let count = after_count.or(before_count).or(replay_count);

	Ok((txn, Installed { count, replay, state: installed }))
}

/// Stages a remote join's two transitions, the response's state then the join's
/// change to it, and after them the response's membership replay.
///
/// The new state's counts come first, then the replay's. The oldest is kept for
/// the caller to hold through the commit. A younger one may retire at once: while
/// the oldest is held, no sync advances past either's rows.
#[implement(super::super::Service)]
async fn stage_join<'a>(
	&'a self,
	txn: Txn,
	joined: JoinedState,
	replay: Replay<'a>,
	Installing { member_recounts, pdu, state_lock, .. }: Installing<'a>,
) -> Result<(Txn, Installed<'a>)> {
	debug_assert!(txn.is_indexed(), "a remote join's write reads through its replay's rows");

	let state = &self.services.state;
	let (txn, StagedState { shortstatehash, count }) = state
		.stage_joined_state(txn, pdu, joined, state_lock)
		.await?;

	let (txn, replay, replay_count) = state
		.stage_replay(txn, replay, !member_recounts)
		.await;

	let installed = Installed {
		count: count.or(replay_count),
		replay: Some(replay),
		state: Some(shortstatehash),
	};

	Ok((txn, installed))
}

/// Stages the deletes of a promoted event's soft-fail marker and withheld
/// candidate row, both blind.
///
/// Both commit with the event's timeline entry, whether or not the event was
/// withheld as a sticky candidate; an absent candidate needs no special
/// handling.
#[implement(super::super::Service)]
fn stage_promotion(&self, mut txn: Txn, shortroomid: ShortRoomId, event_id: &EventId) -> Txn {
	self.services
		.pdu_metadata
		.stage_soft_fail_cleared(&mut txn, event_id);

	self.services
		.sticky
		.stage_promoted(&mut txn, shortroomid, event_id);

	txn
}

/// Whether the room state an event installs replaces the room's current state.
///
/// A new state always replaces it, and a kept one never does: a local message, a
/// state event already its key's entry, or a remote join into the state the room
/// already has. A bare event replaces nothing. A replacement has the room's
/// withheld sticky events weighed again once the event commits.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn replaces_room_state(&self) -> bool {
	match self {
		| Self::Bare => false,
		| Self::Local(state) => state.changes_state(),
		| Self::Join(join) => join.joined.replaces(),
		| Self::Incoming(state) => state
			.after
			.as_ref()
			.is_some_and(|after| after.state.version.is_some()),
	}
}

/// Whether the install leaves the room's state at a version it names.
///
/// A local event and a remote join always name it, whether they move the room's
/// state or keep it, as does an accepted federated event prepared with the
/// room's next state. One prepared without it and a bare event leave the room's
/// pointer as it is and name nothing.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn names_state(&self) -> bool {
	match self {
		| Self::Bare => false,
		| Self::Local(_) | Self::Join(_) => true,
		| Self::Incoming(state) => state.after.is_some(),
	}
}

/// Yields the users the install's replay makes leave the room or bans.
///
/// Only an accepted federated event's install and a remote join's replay
/// memberships; any other yields none.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn departed(&self) -> impl Iterator<Item = &UserId> + Send + '_ {
	let replay = match self {
		| Self::Incoming(state) => state.replay.as_ref(),
		| Self::Join(join) => Some(&join.replay),
		| _ => None,
	};

	replay.into_iter().flat_map(Replay::departed)
}

/// Returns the joined-member changes prepared for an incoming event or a
/// remote join.
///
/// `None` for a local or a bare event, whose push reads the members as
/// indexed. An accepted federated event and a remote join always
/// carry a view, one with no changes when the state changes no member's joined
/// standing.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn joins(&self) -> Option<&Joins<'a>> {
	match self {
		| Self::Incoming(state) => Some(&state.joins),
		| Self::Join(join) => Some(&join.joins),
		| _ => None,
	}
}

/// Returns the state an event's readers see in place of the room's current
/// state, if any.
///
/// Only a remote join has one: the state its response names, while the room's
/// state pointer still names the room's committed state or nothing; the pointer
/// moves only in the join's write. Every other install reads the room's current
/// state, which its state lock holds still. `None` here means "read the room's
/// state", never "before the create".
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn view(&self) -> Option<&'a StateMap<OwnedEventId>> {
	match self {
		| Self::Join(join) => Some(join.state),
		| _ => None,
	}
}

/// Opens the write an event's install stages into.
///
/// A remote join's write is indexed from the start: its replay queues a row
/// per member, and the join's own recount reads through them.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn txn(&self, db: &Database) -> Txn {
	match self {
		| Self::Join(_) => db.indexed_txn(),
		| _ => db.txn(),
	}
}
