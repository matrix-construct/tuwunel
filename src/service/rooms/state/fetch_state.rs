use ruma::{EventId, OwnedEventId, events::StateEventType};
use tuwunel_core::{Result, err};
use tuwunel_matrix::{
	PduEvent, StateKey,
	room::state::resolution::{FetchState, StateMap},
};

use crate::Services;

#[cfg(test)]
mod tests;

/// Fetches state events named by a held state map.
///
/// An absent key is missing state. An event named by the map but absent from the
/// timeline is a storage failure.
#[derive(Clone, Copy)]
pub(crate) struct HeldState<'a> {
	/// Services used to read event storage.
	pub(crate) services: &'a Services,

	/// Held state event IDs by type and state key.
	pub(crate) ids: &'a StateMap<OwnedEventId>,
}

impl FetchState for HeldState<'_> {
	type Pdu = PduEvent;

	async fn get(self, event_type: StateEventType, state_key: StateKey) -> Result<Self::Pdu> {
		let event_id = self
			.ids
			.get(&(event_type, state_key))
			.ok_or_else(|| err!(Request(NotFound("State key is absent from the held map."))))?;

		stored(self.services, event_id).await
	}
}

/// Reads an event a held map names, whose absence is a storage failure.
async fn stored(services: &Services, event_id: &EventId) -> Result<PduEvent> {
	services
		.timeline
		.get_pdu(event_id)
		.await
		.map_err(|error| match error {
			| error if !error.is_not_found() => error,
			| _ => err!(Database("State map references missing event {event_id}.")),
		})
}
