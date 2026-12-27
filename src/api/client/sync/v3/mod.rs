use ruma::{
	OwnedUserId, RoomId,
	api::client::{
		filter::FilterDefinition,
		sync::sync_events::v3::{State as RoomState, StateEvents},
	},
};
use tuwunel_core::{Error, debug_error, err};
use tuwunel_matrix::pdu::{PduEvent, Requester};
use tuwunel_service::{
	Services,
	rooms::{lazy_loading::Witness, short::ShortStateHash},
};

pub use self::state::calculate_heroes;
pub(crate) use self::sync_events::sync_events_route;

mod account_data;
mod ephemeral;
mod joined;
mod left;
mod state;
mod sync_events;

#[cfg(test)]
mod tests;

/// Carries one sync pass's inputs to every room it loads.
///
/// They are the same for every room; what a loader reads for its own room is
/// passed beside them.
#[derive(Clone, Copy)]
struct Params<'a> {
	services: &'a Services,
	requester: Requester<'a>,
	since: u64,

	/// Tells a sync that named no position from one that named zero.
	profile_since: Option<u64>,
	next_batch: u64,
	full_state: bool,
	state_after: StateAfter,
	filter: &'a FilterDefinition,
}

#[derive(Default)]
struct StateChanges {
	heroes: Option<Vec<OwnedUserId>>,
	joined_member_count: Option<u64>,
	invited_member_count: Option<u64>,
	state_events: Vec<PduEvent>,

	/// Witnessed members' current state, lazily loaded for display; never a
	/// membership change, so the device-list scan leaves them out.
	lazy_members: Vec<PduEvent>,
}

#[derive(Clone, Copy)]
struct StateChangeParams<'a> {
	full_state: bool,
	state_after: StateAfter,
	since_shortstatehash: Option<ShortStateHash>,
	horizon_shortstatehash: Option<ShortStateHash>,
	after_shortstatehash: Option<ShortStateHash>,
	current_shortstatehash: ShortStateHash,
	joined_since_last_sync: bool,

	/// Current state events the caller sends beside these; a membership among
	/// them needs the member counts.
	hidden: &'a [PduEvent],
	witness: Option<&'a Witness>,
	include_heroes: bool,
}

/// MSC4222 `state_after` opt-in: which room-state field the response carries.
#[derive(Clone, Copy, Debug)]
enum StateAfter {
	Off,
	Stable,
	Unstable,
}

impl StateAfter {
	fn requested(self) -> bool { !matches!(self, Self::Off) }

	/// Picks the snapshot the response's state is drawn from, when it was found.
	///
	/// MSC4222 `state_after` reads state at the end of the timeline and the
	/// legacy field state at its start.
	fn snapshot(
		self,
		after: Option<ShortStateHash>,
		before: Option<ShortStateHash>,
	) -> Option<ShortStateHash> {
		self.requested()
			.then_some(after)
			.unwrap_or(before)
	}

	fn wrap(self, events: StateEvents) -> RoomState {
		match self {
			| Self::Off => RoomState::Before(events),
			| Self::Stable => RoomState::After(events),
			| Self::Unstable => RoomState::AfterUnstable(events),
		}
	}
}

impl From<(bool, bool)> for StateAfter {
	fn from((stable, unstable): (bool, bool)) -> Self {
		// Unstable opt-in wins: such a client reads the unstable field name.
		match (stable, unstable) {
			| (_, true) => Self::Unstable,
			| (true, _) => Self::Stable,
			| _ => Self::Off,
		}
	}
}

// Keep diagnostic macro expansions under the original tracing target.
fn log_future_since(since: Option<u64>, next_batch: u64) {
	debug_error!(?since, next_batch, "received since > next_batch, clamping");
}

fn missing_room_state(room_id: &RoomId) -> Error {
	err!(Database(error!("Room {room_id} has no state")))
}
