//! Reads at a position on a room's chain.
//!
//! A position between versions reads the newest version at or before it.

#[cfg(test)]
mod tests;

use futures::Stream;
use ruma::{RoomId, events::StateEventType};
use tuwunel_core::{Result, implement, utils::stream::TryReadyExt};
use tuwunel_database::{Interfix, KeyVal, deserialize_key};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use super::{key_buf, run_head};
use crate::rooms::manifold::{
	Service,
	key::{MainKey, Position, RoomPrefix, TypePrefix, decode_cell},
};

/// Reads one cell at a chain position.
///
/// One seek to the cell's key at the position: the first row of the cell's run
/// at or after it answers, and an empty value or no row in the run means the
/// cell is absent there.
///
/// # Errors
///
/// A row of the cell's run whose key is of the wrong length or whose value is
/// neither empty nor one event, or a failed read.
#[implement(Service)]
pub async fn chain_get(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
	position: u64,
) -> Result<Option<ShortEventId>> {
	let event_type = event_type.to_cow_str();
	let key = key_buf::<MainKey<'_>>((room_id, &event_type, state_key, Position(position)));

	run_head(&self.db.roomcellposition_shorteventid, &key)
		.await
		.map(Option::flatten)
}

/// Streams one type's cells present at a chain position, in stored order.
///
/// One pass over the type's runs: for each cell, the scan selects the newest
/// version at or before `position` and omits the cell if that version is
/// absent. A row the scan lands on or answers from that does not decode is an
/// error item, whether or not its cell is present.
#[implement(Service)]
pub fn chain_type<'a>(
	&'a self,
	room_id: &RoomId,
	event_type: &StateEventType,
	position: u64,
) -> impl Stream<Item = Result<(StateKey, ShortEventId)>> + Send + use<'a> {
	let event_type = event_type.to_cow_str();
	let prefix = key_buf::<TypePrefix<'_>>((room_id, &event_type, Interfix));

	self.db
		.roomcellposition_shorteventid
		.raw_stream_prefix_runs(&prefix, [position; 2], present_state_key)
		.ready_try_filter_map(Ok)
}

/// Streams every cell present at a chain position, in stored order.
///
/// One pass over the room's prefix: for each cell, the scan selects the newest
/// version at or before `position` and omits the cell if that version is
/// absent. A cell with many newer rows costs a reseek, not a walk over them.
#[implement(Service)]
pub fn chain_full<'a>(
	&'a self,
	room_id: &RoomId,
	position: u64,
) -> impl Stream<Item = Result<(TypeStateKey, ShortEventId)>> + Send + use<'a> {
	let prefix = key_buf::<RoomPrefix<'_>>((room_id, Interfix));

	self.db
		.roomcellposition_shorteventid
		.raw_stream_prefix_runs(&prefix, [position; 2], present_cell)
		.ready_try_filter_map(Ok)
}

fn present_state_key((key, value): KeyVal<'_>) -> Result<Option<(StateKey, ShortEventId)>> {
	let (_, _, state_key, _) = deserialize_key::<MainKey<'_>>(key)?;

	Ok(decode_cell(value)?.map(|event| (state_key.into(), event)))
}

fn present_cell((key, value): KeyVal<'_>) -> Result<Option<(TypeStateKey, ShortEventId)>> {
	let (_, event_type, state_key, _) = deserialize_key::<MainKey<'_>>(key)?;

	Ok(decode_cell(value)?.map(|event| ((event_type.into(), state_key.into()), event)))
}
