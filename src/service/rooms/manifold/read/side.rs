//! Reads of room state at any version, on the chain or in a side group.
//!
//! A side version's cells are its group's newest rows at or before its
//! position laid over its anchor's chain state, a group's empty row hiding the
//! anchor's cell.

#[cfg(test)]
mod tests;

use futures::{
	Stream, TryStreamExt,
	future::Either::{Left, Right},
};
use ruma::{RoomId, events::StateEventType};
use tuwunel_core::{Result, implement, utils::set::overlay_sorted_stream2_by};
use tuwunel_database::{Interfix, KeyVal, deserialize_key};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use super::{Entry, RunHead, key_buf, run_head};
use crate::rooms::manifold::{
	At, Service, Version,
	key::{GroupPrefix, GroupTypePrefix, Position, SideKey, decode_cell, encoded_cmp, name_cmp},
};

/// Reads one cell at a version.
///
/// A side version reads its group's run first and falls back to the anchor's
/// chain state: two seeks at most. A group row marking the cell absent answers
/// `None` without the fallback.
///
/// # Errors
///
/// A row of the cell's run, in the group or at the anchor, whose key is of the
/// wrong length or whose value is neither empty nor one event, or a failed
/// read.
#[implement(Service)]
pub async fn version_get(
	&self,
	version: &Version,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<ShortEventId>> {
	let room_id = &version.room_id;
	let grouped = match version.at {
		| At::Chain(_) => None,
		| At::Side { group, position, .. } =>
			self.group_get(room_id, group, event_type, state_key, position)
				.await?,
	};

	match grouped {
		| Some(event) => Ok(event),
		| None =>
			self.chain_get(room_id, event_type, state_key, version.at.anchor())
				.await,
	}
}

/// Streams one type's cells present at a version, in stored order.
///
/// A side version merges its group's rows of the type over the anchor's
/// cells: a group row replaces the anchor's value for its cell, and an empty
/// group row omits the cell. A group row that does not decode is an error item,
/// and the anchor's value for its cell, if any, still follows it.
#[implement(Service)]
pub fn version_type<'a>(
	&'a self,
	version: &Version,
	event_type: &StateEventType,
) -> impl Stream<Item = Result<(StateKey, ShortEventId)>> + Send + use<'a> {
	let room_id = &version.room_id;
	let anchored = self.chain_type(room_id, event_type, version.at.anchor());

	match version.at {
		| At::Chain(_) => Left(anchored),
		| At::Side { group, position, .. } => {
			let base = anchored.map_ok(|(state_key, event)| (state_key, Some(event)));
			let top = self.group_type(room_id, group, event_type, position);
			let cmp = |a: &StateKey, b: &StateKey| name_cmp(a, b);

			Right(overlay_sorted_stream2_by(base, top, cmp))
		},
	}
}

/// Streams every cell present at a version, in stored order.
///
/// A side version merges its group's rows over the anchor's cells: a group row
/// replaces the anchor's value for its cell, and an empty group row omits the
/// cell. A group row that does not decode is an error item, and the anchor's
/// value for its cell, if any, still follows it.
#[implement(Service)]
pub fn version_full<'a>(
	&'a self,
	version: &Version,
) -> impl Stream<Item = Result<(TypeStateKey, ShortEventId)>> + Send + use<'a> {
	let room_id = &version.room_id;
	let anchored = self.chain_full(room_id, version.at.anchor());

	match version.at {
		| At::Chain(_) => Left(anchored),
		| At::Side { group, position, .. } => {
			let base = anchored.map_ok(|(cell, event)| (cell, Some(event)));
			let top = self.group_full(room_id, group, position);

			Right(overlay_sorted_stream2_by(base, top, encoded_cmp))
		},
	}
}

/// Streams a group's newest rows at or before a position, one per cell, those
/// marking a cell absent included.
///
/// One pass over the group's prefix; a row that does not decode is an error
/// item.
#[implement(Service)]
pub(crate) fn group_full<'a>(
	&'a self,
	room_id: &RoomId,
	group: u64,
	position: u64,
) -> impl Stream<Item = Result<Entry>> + Send + use<'a> {
	let prefix = key_buf::<GroupPrefix<'_>>((room_id, group, Interfix));

	self.db
		.roomgroupcellposition_shorteventid
		.raw_stream_prefix_runs(&prefix, [position; 2], group_cell)
}

#[implement(Service)]
async fn group_get(
	&self,
	room_id: &RoomId,
	group: u64,
	event_type: &StateEventType,
	state_key: &str,
	position: u64,
) -> Result<RunHead> {
	let event_type = event_type.to_cow_str();
	let key =
		key_buf::<SideKey<'_>>((room_id, group, &event_type, state_key, Position(position)));

	run_head(&self.db.roomgroupcellposition_shorteventid, &key).await
}

#[implement(Service)]
fn group_type<'a>(
	&'a self,
	room_id: &RoomId,
	group: u64,
	event_type: &StateEventType,
	position: u64,
) -> impl Stream<Item = Result<Entry<StateKey>>> + Send + use<'a> {
	let event_type = event_type.to_cow_str();
	let prefix = key_buf::<GroupTypePrefix<'_>>((room_id, group, &event_type, Interfix));

	self.db
		.roomgroupcellposition_shorteventid
		.raw_stream_prefix_runs(&prefix, [position; 2], group_state_key)
}

fn group_state_key((key, value): KeyVal<'_>) -> Result<Entry<StateKey>> {
	let (_, _, _, state_key, _) = deserialize_key::<SideKey<'_>>(key)?;

	Ok((state_key.into(), decode_cell(value)?))
}

fn group_cell((key, value): KeyVal<'_>) -> Result<Entry> {
	let (_, _, event_type, state_key, _) = deserialize_key::<SideKey<'_>>(key)?;

	Ok(((event_type.into(), state_key.into()), decode_cell(value)?))
}
