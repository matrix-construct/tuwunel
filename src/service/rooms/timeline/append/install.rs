//! Installing the room state an appended event carries.
//!
//! A snapshot the caller wrote ahead of the append is only installed. A local
//! event's state is staged in the event's own write, ahead of its count.

use ruma::RoomId;
use tuwunel_core::implement;
use tuwunel_database::Txn;

use super::Install;
use crate::{
	globals::Permit,
	rooms::{short::ShortStateHash, state::StagedState},
};

/// Reads whether the room state an event installs replaces the room's current
/// state.
///
/// A local event replaces it exactly when it gives the room a new snapshot,
/// its previous snapshot being the room's; a local message keeps the snapshot,
/// which changes nothing a state projection depends on. For a snapshot written
/// ahead, an unreadable current snapshot counts as replaced; a local event's
/// unreadable pointer refused it in preparation. A replacement has the room's
/// withheld sticky events weighed again once the event commits. The caller
/// holds the room's state lock, so no other install lands between this read
/// and the event's.
#[implement(super::super::Service)]
#[tracing::instrument(level = "trace", skip_all)]
pub(super) async fn replaces_room_state(&self, room_id: &RoomId, install: &Install) -> bool {
	match install {
		| Install::Local(state) => state.changes_state(),
		| Install::Written(None) => false,
		| Install::Written(Some(shortstatehash)) => self
			.services
			.state
			.get_room_shortstatehash(room_id)
			.await
			.ok()
			.ne(&Some(*shortstatehash)),
	}
}

/// Stages a local event's state in the event's write; a snapshot the caller
/// wrote ahead needs nothing staged.
///
/// Returns the snapshot the event installs, if any, and a local event's new
/// snapshot's count, held unretired until the write commits.
#[implement(super::super::Service)]
pub(super) fn stage_install(
	&self,
	txn: Txn,
	install: Install,
) -> (Txn, Option<ShortStateHash>, Option<Permit>) {
	match install {
		| Install::Written(shortstatehash) => (txn, shortstatehash, None),
		| Install::Local(state) => {
			let (txn, StagedState { shortstatehash, count }) =
				self.services.state.stage_local_state(txn, state);

			(txn, Some(shortstatehash), count)
		},
	}
}
