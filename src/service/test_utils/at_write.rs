//! A sample taken at an event's write.
//!
//! A test appends an event while a probe armed on its mapping counts what ran
//! ahead of the write, so an action that belongs after the commit shows up if
//! it moves ahead.

use std::{
	iter::once,
	pin::pin,
	sync::{Arc, OnceLock},
	task::{Wake, Waker},
};

use ruma::CanonicalJsonObject;
use tuwunel_core::Result;
use tuwunel_matrix::pdu::PduEvent;

use super::poll_once;
use crate::{
	Services,
	rooms::{state::LocalState, timeline::RoomMutexGuard},
};

/// The probe's waker runs the sample synchronously and keeps the first value.
struct Sampled<Sample> {
	sample: Sample,
	sampled: OnceLock<usize>,
}

/// An event prepared for a sampled append.
///
/// `state` was prepared for `pdu` while `state_lock` was held.
pub(crate) struct Append<'a> {
	pub(crate) pdu: &'a PduEvent,
	pub(crate) json: CanonicalJsonObject,
	pub(crate) state: LocalState,
	pub(crate) state_lock: &'a RoomMutexGuard,
}

/// Appends the event, sampling `sample` when its mapping is first written.
///
/// The sample runs inside the event's commit, so it counts what ran ahead of
/// the write and nothing that runs after it. Append errors propagate; after a
/// successful append, `None` means the watcher never woke.
pub(crate) async fn sampled_at_write<Sample>(
	services: &Services,
	Append { pdu, json, state, state_lock }: Append<'_>,
	sample: Sample,
) -> Result<Option<usize>>
where
	Sample: Fn() -> usize + Send + Sync + 'static,
{
	let probe = Arc::new(Sampled { sample, sampled: OnceLock::new() });
	let mapped = pin!(services.db["eventid_pduid"].watch_raw_prefix_once(&pdu.event_id));

	assert!(
		poll_once(mapped, &Waker::from(probe.clone())).is_pending(),
		"the watcher is armed"
	);

	services
		.timeline
		.append_local_pdu(pdu, json, once(pdu.event_id.as_ref()), state, state_lock)
		.await?;

	Ok(probe.sampled.get().copied())
}

impl<Sample> Wake for Sampled<Sample>
where
	Sample: Fn() -> usize + Send + Sync,
{
	fn wake(self: Arc<Self>) { self.wake_by_ref(); }

	fn wake_by_ref(self: &Arc<Self>) { self.sampled.set((self.sample)()).ok(); }
}
