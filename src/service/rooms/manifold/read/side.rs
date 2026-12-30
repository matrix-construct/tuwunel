//! Reads of room state at any version, on the chain or in a side group.
//!
//! A side version's cells are its group's newest rows at or before its
//! position laid over its anchor's chain state, a group's empty row hiding the
//! anchor's cell. A group row whose value does not decode still names its cell,
//! so it hides the anchor's cell too and the read answers with its error.

#[cfg(test)]
mod tests;

use futures::{
	Stream, StreamExt, TryStreamExt,
	future::Either::{Left, Right},
};
use ruma::{RoomId, events::StateEventType};
use tuwunel_core::{
	Result, implement,
	utils::{set::overlay_sorted_stream2_by, stream::TryReadyExt},
};
use tuwunel_database::{Interfix, KeyVal, deserialize_key};
use tuwunel_matrix::{ShortEventId, StateKey, TypeStateKey};

use super::{Entry, RunHead, key_buf, run_head};
use crate::rooms::manifold::{
	At, Service, Version,
	key::{GroupPrefix, GroupTypePrefix, Position, SideKey, decode_cell, encoded_cmp, name_cmp},
};

// A group's newest row for a cell as it lies over the anchor's: `None` marks the
// cell absent, and a value that does not decode stays the cell's own error.
type Laid<K = TypeStateKey> = (K, Option<Result<ShortEventId>>);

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
/// group row omits the cell. A group row whose value does not decode is an error
/// item in its cell's place, the anchor's value hidden; one whose key does not
/// decode names no cell, so it is an error item on its own and hides nothing.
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
			let base = anchored.map_ok(laid);
			let top = self.group_type(room_id, group, event_type, position);
			let cmp = |a: &StateKey, b: &StateKey| name_cmp(a, b);

			Right(overlay_sorted_stream2_by(base, top, cmp).map(placed))
		},
	}
}

/// Streams every cell present at a version, in stored order.
///
/// A side version merges its group's rows over the anchor's cells: a group row
/// replaces the anchor's value for its cell, and an empty group row omits the
/// cell. A group row whose value does not decode is an error item in its cell's
/// place, the anchor's value hidden; one whose key does not decode names no
/// cell, so it is an error item on its own and hides nothing.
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
			let base = anchored.map_ok(laid);
			let top = self.group_laid(room_id, group, position);

			Right(overlay_sorted_stream2_by(base, top, encoded_cmp).map(placed))
		},
	}
}

fn laid<K>((cell, event): (K, ShortEventId)) -> Laid<K> { (cell, Some(Ok(event))) }

/// Returns a merged cell's event, or the error of the group row that won it.
///
/// The error stays inside the entry until the merge is over: outside it, the row
/// would name no cell and the anchor's value would follow.
fn placed<K>(merged: Result<(K, Result<ShortEventId>)>) -> Result<(K, ShortEventId)> {
	let (cell, event) = merged?;

	event.map(|event| (cell, event))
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
	self.group_laid(room_id, group, position)
		.ready_and_then(|(cell, laid)| Ok((cell, laid.transpose()?)))
}

#[implement(Service)]
fn group_laid<'a>(
	&'a self,
	room_id: &RoomId,
	group: u64,
	position: u64,
) -> impl Stream<Item = Result<Laid>> + Send + use<'a> {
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
) -> impl Stream<Item = Result<Laid<StateKey>>> + Send + use<'a> {
	let event_type = event_type.to_cow_str();
	let prefix = key_buf::<GroupTypePrefix<'_>>((room_id, group, &event_type, Interfix));

	self.db
		.roomgroupcellposition_shorteventid
		.raw_stream_prefix_runs(&prefix, [position; 2], group_state_key)
}

fn group_state_key((key, value): KeyVal<'_>) -> Result<Laid<StateKey>> {
	let (_, _, _, state_key, _) = deserialize_key::<SideKey<'_>>(key)?;

	Ok((state_key.into(), decode_cell(value).transpose()))
}

fn group_cell((key, value): KeyVal<'_>) -> Result<Laid> {
	let (_, _, event_type, state_key, _) = deserialize_key::<SideKey<'_>>(key)?;

	Ok(((event_type.into(), state_key.into()), decode_cell(value).transpose()))
}
