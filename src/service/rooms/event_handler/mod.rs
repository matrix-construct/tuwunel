//! Incoming event handling, from the first signature check to the timeline.
//!
//! The service authorizes incoming PDUs, fetches the events they depend on,
//! derives their state and appends them. Observability counters cover the
//! local state build, the previous-event walk and the backoff verdicts. A
//! per-room history keeps the previous-event walk passes for up to three days.

mod acl_check;
mod backoff;
mod eval;
mod fetch_auth;
mod fetch_prev;
mod fetch_state;
mod handle_incoming_pdu;
mod handle_outlier_pdu;
mod handle_prev_pdu;
mod outlier_state;
mod parse_incoming_pdu;
mod policy_server;
mod prev_walk;
mod provenance;
mod release;
mod resolve_state;
mod state_at_incoming;
mod state_local_build;
mod upgrade_outlier_pdu;

#[cfg(test)]
use std::sync::OnceLock;
use std::{fmt::Write, num::NonZeroUsize, sync::Arc};

use async_trait::async_trait;
use loole::{Receiver, Sender, unbounded};
use ruma::{OwnedRoomId, RoomVersionId, events::AnyStrippedStateEvent, serde::Raw};
use tuwunel_core::{Result, utils::MutexMap};
use tuwunel_database::Map;

#[cfg(test)]
use self::fetch_state::StateIds;
pub(super) use self::parse_incoming_pdu::{Requested, parse_requested_pdu};
use self::{
	backoff::BackoffCounters,
	prev_walk::{InFlightWalks, PrevWalkCounters},
	release::Release,
	state_local_build::StateLocalCounters,
};
pub use self::{
	backoff::{BackoffMetrics, Verdicts},
	policy_server::{OutgoingPolicy, PolicyCheck},
	prev_walk::{
		InFlightWalk, Outcome as PrevWalkOutcome, PrevWalkMetrics, PrevWalkPass, PrevWalkRoom,
		Walk,
	},
	state_local_build::{LocalBuildReport, StateLocalMetrics},
};
use crate::service::make_name;
#[cfg(test)]
use crate::test_utils::Fault;

/// Handles incoming events: authorization, fetching missing events, state
/// resolution and upgrade into the timeline.
///
/// Federation transactions, joins, invites and backfill all route their PDUs
/// through it.
pub struct Service {
	/// Serializes room federation as the outermost per-room operation.
	///
	/// Acquire it before the state, event or timeline insertion mutex for the
	/// same room. The canonical order is federation, state, the event's
	/// evaluation mutex, then insertion.
	pub mutex_federation: RoomMutexMap,
	services: Arc<crate::services::OnceServices>,
	db: Data,
	state_local: Arc<StateLocalCounters>,
	prev_walk: PrevWalkCounters,

	/// Gapped incoming events whose passes are in flight.
	///
	/// An entry lives exactly as long as its pass. Top-level timeline passes run
	/// under the room's `mutex_federation`, a local join's federation fallback
	/// included, so a room holding that mutex has at most one entry.
	prev_walks_in_flight: InFlightWalks,

	backoff: BackoffCounters,

	/// Redactions whose event arrived, for the worker that weighs them again.
	releases: (Sender<Release>, Receiver<Release>),

	/// Interrupts the read of the event a received redaction names.
	#[cfg(test)]
	pub(crate) weighed_target: Fault,

	/// Fails the read of a re-received event's own soft-fail marker.
	#[cfg(test)]
	pub(crate) standing_marker: Fault,

	/// Fails the read of a previous event's soft-fail marker.
	#[cfg(test)]
	pub(crate) prev_marker: Fault,

	/// Fails the fast check of whether an incoming event is already accepted.
	#[cfg(test)]
	pub(crate) accepted_mapping: Fault,

	/// Answers every fetch of an event's state, once set, without a request.
	#[cfg(test)]
	pub(crate) fetched_state: OnceLock<StateIds>,
}

struct Data {
	eventid_backoff: Arc<Map>,
	eventid_policysigstate: Arc<Map>,
	eventid_resolvedstate: Arc<Map>,
	roomtseventid_prevwalk: Arc<Map>,
}

type RoomMutexMap = MutexMap<OwnedRoomId, ()>;

// Distinct candidate servers tried per fetch, not retries per server.
const EVENT_FETCH_ATTEMPT_LIMIT: NonZeroUsize = NonZeroUsize::new(3).unwrap();

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			mutex_federation: RoomMutexMap::new(),
			services: args.services.clone(),
			state_local: Arc::new(StateLocalCounters::default()),
			prev_walk: PrevWalkCounters::default(),
			prev_walks_in_flight: InFlightWalks::default(),
			backoff: BackoffCounters::default(),
			releases: unbounded(),
			db: Data {
				eventid_backoff: args.db["eventid_backoff"].clone(),
				eventid_policysigstate: args.db["eventid_policysigstate"].clone(),
				eventid_resolvedstate: args.db["eventid_resolvedstate"].clone(),
				roomtseventid_prevwalk: args.db["roomtseventid_prevwalk"].clone(),
			},
			#[cfg(test)]
			weighed_target: Fault::default(),
			#[cfg(test)]
			standing_marker: Fault::default(),
			#[cfg(test)]
			prev_marker: Fault::default(),
			#[cfg(test)]
			accepted_mapping: Fault::default(),
			#[cfg(test)]
			fetched_state: OnceLock::new(),
		}))
	}

	#[tracing::instrument(level = "debug", skip_all)]
	async fn worker(self: Arc<Self>) -> Result {
		if self.services.db.is_read_only() {
			return Ok(()); // Weighing an event again writes its outcome.
		}

		self.release_worker().await;

		Ok(())
	}

	async fn interrupt(&self) {
		let (sender, _) = &self.releases;

		if !sender.is_closed() {
			sender.close();
		}
	}

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let mutex_federation = self.mutex_federation.len();

		writeln!(out, "- federation_mutex: {mutex_federation}")?;

		let prev_walks_in_flight = self.prev_walks_in_flight_count();

		writeln!(out, "- prev_walks_in_flight: {prev_walks_in_flight}")?;

		Ok(())
	}

	async fn clear_cache(&self) {
		self.db.eventid_backoff.clear_logged().await;
		self.db.eventid_resolvedstate.clear_logged().await;
	}

	fn name(&self) -> &str { make_name(module_path!()) }
}

/// Extract a room's version from the create event in a stripped-state list (as
/// stored for an out-of-band invite or knock).
fn room_version_of(stripped: &[Raw<AnyStrippedStateEvent>]) -> Option<RoomVersionId> {
	stripped
		.iter()
		.find_map(|event| match event.deserialize() {
			| Ok(AnyStrippedStateEvent::RoomCreate(create)) => Some(create.content.room_version),
			| _ => None,
		})
}
