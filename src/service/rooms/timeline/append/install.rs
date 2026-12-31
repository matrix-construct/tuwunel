//! Installing the room state an appended event carries.
//!
//! A bare event installs nothing. A local event's state, an accepted federated
//! event's association and membership replay, and a remote join's replay and
//! state, are staged in the event's own write, ahead of its count.

use ruma::{EventId, OwnedEventId, RoomId, UserId};
use tuwunel_core::{Result, boxed, implement, utils::OptionExt};
use tuwunel_database::{Database, Txn};
use tuwunel_matrix::{Event, PduEvent, room::state::resolution::StateMap};

use super::{IncomingState, Install, JoinState, PreparedMember, RoomMutexGuard};
use crate::{
	globals::Permit,
	rooms::{
		short::{ShortRoomId, ShortStateHash},
		state::{Joins, LocalState, Replay, StagedReplay, StagedState},
	},
};

/// What an event's room state is staged from.
///
/// `member_recounts` tells that the event's own member transition, staged later
/// in the write, rebuilds the room's counts, so the replay leaves them.
pub(super) struct Installing<'a> {
	pub(super) install: Install<'a>,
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
	/// The snapshot the event installs as the room's current state, if any.
	pub(super) shortstatehash: Option<ShortStateHash>,

	/// The oldest count the install took: a local event's new snapshot's, or
	/// the replay's first, else a remote join's new snapshot's.
	pub(super) count: Option<Permit>,

	/// The membership replay staged with the event.
	pub(super) replay: Option<StagedReplay<'a>>,
}

/// Reads whether the room state an event installs replaces the room's current
/// state.
///
/// A local event replaces it exactly when it gives the room a new snapshot,
/// its previous snapshot being the room's; a local message keeps the snapshot,
/// which changes nothing a state projection depends on. A remote join replaces
/// it unless the join keeps a pre-join snapshot that is already the room's,
/// read under the lock. For a federated event's next snapshot, an unreadable
/// current snapshot counts as replaced; a local event's unreadable pointer
/// refused it in preparation. A bare event replaces nothing. A replacement has
/// the room's withheld sticky events weighed again once the event commits. The
/// caller holds the room's state lock, so no other install lands between this
/// read and the event's.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn replaces_room_state(&self, room_id: &RoomId, install: &Install<'_>) -> bool {
	let next = match install {
		| Install::Bare => return false,
		| Install::Local(state) => return state.changes_state(),
		| Install::Join(join) =>
			return join.local.changes_state() || join.committed != Some(join.before),
		| Install::Incoming(state) => state.after,
	};

	next.map_async(async |next| {
		self.services
			.state
			.get_room_shortstatehash(room_id)
			.await
			.ok()
			.ne(&Some(next))
	})
	.await
	.unwrap_or(false)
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
/// A federated event's or a remote join's membership replay takes its counts
/// here, before the event's association with its state is staged; a promoted
/// federated event also has its soft-fail markers deleted. The replay rebuilds
/// the room's counts unless `member_recounts`, when the event's own member
/// transition, staged later in the write, rebuilds them over the replay's rows.
/// A remote join also removes the room's stored version, since the state it
/// replaces can hold another create event.
///
/// # Errors
///
/// State the room refuses, before the event's count is taken; the caller drops
/// the write.
#[implement(super::super::Service)]
// size firewall
#[boxed(debug)]
pub(super) async fn stage_install<'a>(
	&'a self,
	txn: Txn,
	Installing {
		install,
		member_recounts,
		shortroomid,
		pdu,
		state_lock,
	}: Installing<'a>,
) -> Result<(Txn, Installed<'a>)> {
	match install {
		| Install::Bare => {
			let installed = Installed {
				shortstatehash: None,
				count: None,
				replay: None,
			};

			Ok((txn, installed))
		},
		| Install::Incoming(state) => {
			let staged = self
				.stage_incoming(txn, state, member_recounts, shortroomid, pdu.event_id())
				.await;

			Ok(staged)
		},
		| Install::Join(join) => {
			// Push's view is spent; the staging's await carries only its inputs.
			let JoinState { local, replay, joins, .. } = *join;

			drop(joins);

			let txn = self
				.services
				.state
				.stage_version_removal(txn, pdu.room_id());

			self.stage_join(txn, local, replay, member_recounts, state_lock)
				.await
		},
		| Install::Local(state) => {
			let (txn, StagedState { shortstatehash, count }) = self
				.services
				.state
				.stage_local_state(txn, state, state_lock)?;

			let installed = Installed {
				shortstatehash: Some(shortstatehash),
				count,
				replay: None,
			};

			Ok((txn, installed))
		},
	}
}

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
	member_recounts: bool,
	shortroomid: ShortRoomId,
	event_id: &'a EventId,
) -> (Txn, Installed<'a>) {
	let state = &self.services.state;
	let (txn, replay, count) = match replay {
		| None => (txn, None, None),
		| Some(replay) => {
			let (txn, staged, count) = state
				.stage_replay(txn, replay, !member_recounts)
				.await;

			(txn, Some(staged), count)
		},
	};

	let txn = state.stage_event_state(txn, shorteventid, before, None);
	let txn = match promoted {
		| true => self.stage_promotion(txn, shortroomid, event_id),
		| false => txn,
	};

	(txn, Installed { shortstatehash: after, count, replay })
}

/// Stages a remote join's two transitions: the response's membership replay,
/// then the join's association with the pre-join snapshot and its own
/// snapshot's delta.
///
/// The replay's counts come first, then the join's snapshot's; the oldest is
/// kept for the caller to hold through the commit, and a younger one retires
/// at once, behind it.
#[implement(super::super::Service)]
async fn stage_join<'a>(
	&'a self,
	txn: Txn,
	local: LocalState,
	replay: Replay<'a>,
	member_recounts: bool,
	state_lock: &RoomMutexGuard,
) -> Result<(Txn, Installed<'a>)> {
	debug_assert!(txn.is_indexed(), "a remote join's write reads through its replay's rows");

	let state = &self.services.state;
	let (txn, replay, replay_count) = state
		.stage_replay(txn, replay, !member_recounts)
		.await;

	let (txn, StagedState { shortstatehash, count }) =
		state.stage_local_state(txn, local, state_lock)?;

	let installed = Installed {
		shortstatehash: Some(shortstatehash),
		count: replay_count.or(count),
		replay: Some(replay),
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
