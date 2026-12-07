//! Installing the room state an appended event carries.
//!
//! A snapshot the caller wrote ahead of the append is only installed. A local
//! event's state, and an accepted federated event's association and membership
//! replay, are staged in the event's own write, ahead of its count.

use ruma::{EventId, RoomId, UserId};
use tuwunel_core::{implement, utils::OptionExt};
use tuwunel_database::Txn;

use super::{IncomingState, Install, PreparedMember};
use crate::{
	globals::Permit,
	rooms::{
		short::{ShortRoomId, ShortStateHash},
		state::{Joins, Replay, StagedReplay, StagedState},
	},
};

/// The room state an event's write installs, as staged.
///
/// The caller keeps it until the write commits, then finishes the replay and
/// drops the count.
pub(super) struct Installed<'a> {
	/// The snapshot the event installs as the room's current state, if any.
	pub(super) shortstatehash: Option<ShortStateHash>,

	/// The oldest count the install took: a local event's new snapshot's, or
	/// the replay's first.
	pub(super) count: Option<Permit>,

	/// The membership replay staged with the event.
	pub(super) replay: Option<StagedReplay<'a>>,
}

/// Reads whether the room state an event installs replaces the room's current
/// state.
///
/// A local event replaces it exactly when it gives the room a new snapshot,
/// its previous snapshot being the room's; a local message keeps the snapshot,
/// which changes nothing a state projection depends on. For a snapshot written
/// ahead or a federated event's next snapshot, an unreadable current snapshot
/// counts as replaced; a local event's unreadable pointer refused it in
/// preparation. A replacement has the room's withheld sticky events weighed
/// again once the event commits. The caller holds the room's state lock, so no
/// other install lands between this read and the event's.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn replaces_room_state(&self, room_id: &RoomId, install: &Install<'_>) -> bool {
	let next = match install {
		| Install::Local(state) => return state.changes_state(),
		| Install::Written(next) => *next,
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
#[cfg_attr(debug_assertions, tuwunel_core::async_noinline)]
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
	let Install::Incoming(state) = install else {
		return install;
	};

	let replay = state
		.replay
		.map_async(|replay| {
			self.services
				.state
				.read_replay_copies(replay, below)
		})
		.await;

	Install::Incoming(IncomingState { replay, ..state })
}

/// Stages a local event's state, or an accepted federated event's, in the
/// event's write; a snapshot the caller wrote ahead needs nothing staged.
///
/// A federated event's membership replay takes its counts here, its
/// association is staged, and an event leaving the soft-failed set has its
/// markers deleted. The replay rebuilds the room's counts unless
/// `member_recounts`, when the event's own member transition, staged later in
/// the write, rebuilds them over the replay's rows.
#[implement(super::super::Service)]
// size firewall
#[cfg_attr(debug_assertions, tuwunel_core::async_noinline)]
pub(super) async fn stage_install<'a>(
	&'a self,
	txn: Txn,
	install: Install<'a>,
	member_recounts: bool,
	shortroomid: ShortRoomId,
	event_id: &'a EventId,
) -> (Txn, Installed<'a>) {
	match install {
		| Install::Written(shortstatehash) => (txn, Installed {
			shortstatehash,
			count: None,
			replay: None,
		}),
		| Install::Incoming(state) =>
			self.stage_incoming(txn, state, member_recounts, shortroomid, event_id)
				.await,
		| Install::Local(state) => {
			let (txn, StagedState { shortstatehash, count }) =
				self.services.state.stage_local_state(txn, state);

			(txn, Installed {
				shortstatehash: Some(shortstatehash),
				count,
				replay: None,
			})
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

	let txn = state.stage_event_state(txn, shorteventid, before);
	let txn = match promoted {
		| true => self.stage_promotion(txn, shortroomid, event_id),
		| false => txn,
	};

	(txn, Installed { shortstatehash: after, count, replay })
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
/// Only an accepted federated event's install replays memberships; any other
/// yields none.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn departed(&self) -> impl Iterator<Item = &UserId> + Send + '_ {
	let replay = match self {
		| Self::Incoming(state) => state.replay.as_ref(),
		| _ => None,
	};

	replay.into_iter().flat_map(Replay::departed)
}

/// Returns the joined-member changes prepared for an incoming event.
///
/// `None` for a local event or a snapshot written ahead, whose push reads the
/// members as indexed. An accepted federated event always carries a view, one
/// with no changes when its state changes no member's joined standing.
#[implement(Install, generics = "<'a>", params = "<'a>")]
pub(super) fn joins(&self) -> Option<&Joins<'a>> {
	match self {
		| Self::Incoming(state) => Some(&state.joins),
		| _ => None,
	}
}
