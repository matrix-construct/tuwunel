//! Counts what migrating a database's room state would write, without
//! writing.
//!
//! The census and the builder are the migration's own, handed a sink that
//! counts each row instead of writing it. Current state rows, which the
//! migration's builder does not yet emit, are counted from each room's head
//! state through the emitter its writer will use.

#[cfg(test)]
mod tests;

use futures::{TryFutureExt, TryStreamExt};
use ruma::RoomId;
use tuwunel_core::{Err, Result, boxed, utils::math::try_into};

use super::{
	MARKER,
	build::{Built, Head, build_rooms},
	census::{Census, census},
	legacy::{Cells, Legacy, Snapshot},
	sink::Count,
};
use crate::{
	Services,
	migrations::markers::present as stamped,
	rooms::{manifold::current_rows, short::ShortStateHash},
};

// A head's version and the cells its snapshot holds.
type HeadState = (ShortStateHash, Cells);

/// What migrating this database's room state would write, and the working set
/// it would hold.
///
/// Rows and bytes are exact. The working set is counted in its parts, not
/// measured.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Estimate {
	/// Rows and encoded bytes by map, current state included.
	pub rows: Count,

	/// Rooms with referenced snapshots or a pointer.
	pub rooms: u64,

	/// Referenced snapshots a room claims; `unplaced` counts the rest.
	pub snapshots: u64,

	/// The most referenced snapshots one room holds.
	pub largest_room: u64,

	/// The most cells one room's current state holds.
	pub largest_state: u64,

	/// Layers the census walked, referenced or not.
	pub layers: u64,

	/// The most cells one snapshot read holds: the room-at-a-time part of the
	/// working set.
	pub largest_read: u64,

	/// Bytes the reverse dictionary holds in memory.
	pub dictionary: usize,

	/// Rooms whose pointer's snapshot does not read, left as they are.
	pub skipped: u64,

	/// Snapshots that do not read.
	pub unreadable: u64,

	/// Entries left out of the snapshots that read.
	pub dropped: u64,

	/// Referenced snapshots no room claims.
	pub unplaced: u64,

	/// Reference rows that do not decode.
	pub damaged: u64,
}

/// Counts what migrating this database's room state would write, writing
/// nothing.
///
/// It reads every referenced legacy snapshot room by room, as the migration
/// does, so on a large server it takes minutes. Writes meanwhile can leave the
/// census and a room's reads at different points in time, and count entries
/// written meanwhile as left out.
///
/// # Errors
///
/// When the room state has already migrated, or a read fails.
// size firewall: the future holds the census, the reader and the build
#[boxed]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn estimate(services: &Services) -> Result<Estimate> {
	if stamped(&services.db, MARKER).await? {
		return Err!("This database's room state has already migrated.");
	}

	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;
	let survey = surveyed(&legacy, &census)?;
	let (rows, estimate) = built(&legacy, &census, survey, Count::default()).await?;
	let rows = Count { current: estimate.rows.current, ..rows };

	Ok(Estimate { rows, ..estimate })
}

fn surveyed(legacy: &Legacy, census: &Census) -> Result<Estimate> {
	let (snapshots, largest_room) = census
		.rooms
		.values()
		.map(|room| room.handles.len())
		.fold((0_usize, 0_usize), |(total, largest), held| {
			(total.saturating_add(held), largest.max(held))
		});

	Ok(Estimate {
		rooms: try_into(census.rooms.len())?,
		snapshots: try_into(snapshots)?,
		largest_room: try_into(largest_room)?,
		layers: census.layers,
		dictionary: legacy.dictionary_bytes(),
		unplaced: census.unplaced,
		damaged: census.damaged,
		..Estimate::default()
	})
}

// The build holds its count until its stream ends, so the fold counts current
// state rows into the estimate's own.
async fn built(
	legacy: &Legacy,
	census: &Census,
	survey: Estimate,
	mut rows: Count,
) -> Result<(Count, Estimate)> {
	let estimate = rooms_tallied(legacy, census, survey, &mut rows).await?;

	Ok((rows, estimate))
}

async fn rooms_tallied(
	legacy: &Legacy,
	census: &Census,
	survey: Estimate,
	rows: &mut Count,
) -> Result<Estimate> {
	build_rooms(legacy, census, rows)
		.try_fold(survey, |estimate, room| tallied(legacy, census, estimate, room))
		.await
}

// A room's current state is read as its build ends, so one room's state is
// held at a time. A pointerless room's head is its last chain version, which
// gets no current state, and a skipped pointer has no head.
async fn tallied(
	legacy: &Legacy,
	census: &Census,
	estimate: Estimate,
	(room_id, built): (&RoomId, Built),
) -> Result<Estimate> {
	let pointer = census
		.rooms
		.get(room_id)
		.and_then(|room| room.pointer);

	let state = head_state(legacy, pointer.and(built.head)).await?;
	let estimate = with_build(estimate, built);
	let Some((version, cells)) = state else {
		return Ok(estimate);
	};

	counted_current(estimate, room_id, version, &cells)
}

async fn head_state(legacy: &Legacy, head: Option<Head>) -> Result<Option<HeadState>> {
	let Some(Head { version, snapshot }) = head else {
		return Ok(None);
	};

	legacy
		.full_state(snapshot)
		.map_ok(|Snapshot { state, .. }| state.map(|cells| (version, cells)))
		.await
}

fn with_build(
	estimate: Estimate,
	Built {
		skipped, unreadable, dropped, largest, ..
	}: Built,
) -> Estimate {
	Estimate {
		largest_read: estimate.largest_read.max(largest),
		skipped: estimate.skipped.saturating_add(skipped.into()),
		unreadable: estimate.unreadable.saturating_add(unreadable),
		dropped: estimate.dropped.saturating_add(dropped),
		..estimate
	}
}

fn counted_current(
	estimate: Estimate,
	room_id: &RoomId,
	version: ShortStateHash,
	cells: &Cells,
) -> Result<Estimate> {
	let largest_state = estimate.largest_state.max(try_into(cells.len())?);
	let present = cells
		.iter()
		.map(|(cell, event)| (cell, Some(*event)));

	let rows = estimate
		.rows
		.with_current(current_rows(room_id, version, present));

	Ok(Estimate { rows, largest_state, ..estimate })
}
