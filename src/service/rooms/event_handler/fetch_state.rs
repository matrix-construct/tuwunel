use std::collections::btree_map::Entry;

use futures::FutureExt;
use ruma::{OwnedEventId, RoomId, ServerName, events::StateEventType};
use serde::Deserialize;
use tuwunel_core::{Err, Result, debug, debug_warn, err, implement};
use tuwunel_matrix::{
	Event, EventTypeExt, PduEvent, pdu::check_room_id, room::state::resolution::StateMap,
};

use super::eval::Eval;
use crate::fetcher::{Op, Opts};

#[cfg(test)]
mod tests;

pub(super) type StateIds = StateMap<OwnedEventId>;

#[derive(Deserialize)]
struct StateIdsResponse {
	pdu_ids: Vec<OwnedEventId>,
}

/// Call /state_ids to find out what the state at this pdu is. We trust the
/// server's response to some extend (sic), but we still do a lot of checks
/// on the events
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(%origin),
)]
pub(super) async fn fetch_state(
	&self,
	eval @ Eval { origin, room_id, event_id, .. }: Eval<'_>,
) -> Result<Option<StateIds>> {
	#[cfg(test)]
	if let Some(state) = self.fetched_state.get() {
		return Ok(Some(state.clone()));
	}

	let opts = Opts::new(Op::StateIds, room_id.to_owned())
		.event_id(event_id.to_owned())
		.hint(origin.to_owned())
		.attempt_limit(super::EVENT_FETCH_ATTEMPT_LIMIT)
		.fanout_for_op();

	let outcome = self
		.services
		.fetcher
		.fetch(opts)
		.await
		.inspect_err(|e| debug_warn!("Fetching state for event failed: {e}"))?;

	let StateIdsResponse { pdu_ids } = serde_json::from_slice(&outcome.bytes)
		.map_err(|e| err!(BadServerResponse("malformed state_ids response: {e}")))?;

	self.assemble_state(pdu_ids, eval, &outcome.origin)
		.await
		.map(Some)
}

/// Walks each distinct state ID and keys the events by type and state key.
///
/// A repeated ID names the same event again, so it is dropped before the walks;
/// two different events for one type and state key still refuse the state.
#[implement(super::Service)]
async fn assemble_state(
	&self,
	pdu_ids: Vec<OwnedEventId>,
	eval @ Eval { room_id, create_event_id, .. }: Eval<'_>,
	responder: &ServerName,
) -> Result<StateIds> {
	let (pdu_ids, repeated) = distinct(pdu_ids);

	if repeated > 0 {
		debug_warn!(%responder, %room_id, repeated, "Dropped repeated state IDs");
	}

	debug!("Fetching state events");
	let state_ids = pdu_ids.iter().map(AsRef::as_ref);
	let events = self
		.fetch_auth(eval, state_ids)
		.boxed() // cold arm: federation fallback
		.await;

	let state = events
		.into_iter()
		.try_fold(StateIds::new(), |state, (pdu, _)| {
			let state_key = room_state_key(&pdu, room_id)?;

			with_event(state, &pdu, state_key)
		})?;

	// The original create event must still be in the state
	let create_entry = state
		.get(&StateEventType::RoomCreate.with_state_key(""))
		.map(AsRef::as_ref);

	if create_entry != Some(create_event_id) {
		return Err!(Database("Incoming event refers to wrong create event."));
	}

	Ok(state)
}

fn distinct(mut pdu_ids: Vec<OwnedEventId>) -> (Vec<OwnedEventId>, usize) {
	let received = pdu_ids.len();

	pdu_ids.sort_unstable();
	pdu_ids.dedup();

	let repeated = received.saturating_sub(pdu_ids.len());

	(pdu_ids, repeated)
}

fn room_state_key<'a>(pdu: &'a PduEvent, room_id: &RoomId) -> Result<&'a str> {
	check_room_id(pdu, room_id)?;
	pdu.state_key()
		.ok_or_else(|| err!(Database("Found non-state pdu in state events.")))
}

/// Adds a state event to a fetched state.
///
/// Two events that share a type and state key fail the whole state, since neither
/// can be told to be the right one.
fn with_event(mut state: StateIds, pdu: &PduEvent, state_key: &str) -> Result<StateIds> {
	match state.entry(pdu.event_type().with_state_key(state_key)) {
		| Entry::Vacant(entry) => entry.insert(pdu.event_id().to_owned()),
		| Entry::Occupied(_) =>
			return Err!(Request(InvalidParam(
				"State event's type and state_key ({:?},{:?}) exists multiple times.",
				pdu.event_type(),
				state_key,
			))),
	};

	Ok(state)
}
