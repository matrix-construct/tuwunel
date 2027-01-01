//! What each group of reads answers, from the cells the manifold room lists.
//!
//! No state is read here, so an accessor that answers wrongly differs from it. A
//! type or a whole state is named by the index of the room's version.

use ruma::{
	CanonicalJsonObject, EventId, OwnedEventId,
	events::{StateEventType, room::member::MembershipState},
};
use tuwunel_core::{Result, at, itertools::Itertools, ref_at};
use tuwunel_matrix::{Event, room::state::resolution::StateMap};

use super::{CellReads, FullReads, MemberReads, TypeReads};
use crate::{Services, test_utils::manifold_state};

pub(super) async fn cell_reads(services: &Services, held: Option<&EventId>) -> Result<CellReads> {
	let Some(event_id) = held else {
		return Ok(CellReads::default());
	};

	let shorteventid = services.short.get_shorteventid(event_id).await?;
	let content: CanonicalJsonObject = services
		.timeline
		.get_pdu(event_id)
		.await?
		.get_content()?;

	let owned = || Some(event_id.to_owned());

	Ok(CellReads {
		shorteventid: Some(shorteventid),
		event_id: owned(),
		pdu: owned(),
		content: Some(content.clone()),
		tried_content: Some(content),
		contained: true,
	})
}

pub(super) fn member_reads(membership: &MembershipState) -> MemberReads {
	let owned = || membership.clone();
	let joined = matches!(membership, MembershipState::Join);
	let invited = joined || matches!(membership, MembershipState::Invite);

	MemberReads {
		membership: owned(),
		tried: owned(),
		joined,
		invited,
	}
}

pub(super) async fn type_reads(
	services: &Services,
	index: usize,
	event_type: &StateEventType,
) -> Result<TypeReads> {
	let state: StateMap<_> = manifold_state(index)
		.filter(|((kind, _), _)| kind == event_type)
		.collect();

	let cells = services
		.short
		.get_or_create_short_state(&state)
		.await?;

	let shorteventids = cells
		.map(|((_, state_key), shorteventid)| (state_key.clone(), shorteventid))
		.collect();

	let state_keys = state.keys().map(ref_at!(1)).cloned().collect();
	let pdus = sorted_event_ids(&state);

	let event_ids = state
		.into_iter()
		.map(|((_, state_key), event_id)| (state_key, event_id))
		.collect();

	Ok(TypeReads {
		shorteventids,
		event_ids,
		state_keys,
		pdus,
	})
}

fn sorted_event_ids(state: &StateMap<OwnedEventId>) -> Vec<OwnedEventId> {
	state
		.values()
		.cloned()
		.sorted_unstable()
		.collect()
}

pub(super) async fn full_reads(services: &Services, index: usize) -> Result<FullReads> {
	let state: StateMap<_> = manifold_state(index).collect();
	let cells = services
		.short
		.get_or_create_short_state(&state)
		.await?;

	let keyed: Vec<_> = cells
		.map(|(key, shorteventid)| (key.clone(), shorteventid))
		.collect();

	let shorteventids = keyed
		.iter()
		.map(at!(1))
		.sorted_unstable()
		.collect();

	let event_ids = sorted_event_ids(&state);

	let of_alice_alone = state
		.iter()
		.filter(|((kind, state_key), _)| {
			*kind != StateEventType::RoomMember || state_key == "@alice:localhost"
		})
		.map(|(_, event_id)| event_id.clone())
		.sorted_unstable()
		.collect();

	Ok(FullReads {
		shorteventids,
		event_ids: event_ids.clone(),
		of_alice_alone,
		keyed,
		pdus: event_ids,
		full: state.into_iter().collect(),
	})
}
