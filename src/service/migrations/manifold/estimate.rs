//! Counts what migrating a database's room state would write, without
//! writing.
//!
//! The census and the builder are the migration's own, handed a sink that
//! counts each row instead of writing it.

#[cfg(test)]
mod tests;

use tuwunel_core::{
	Err, Result, boxed,
	utils::{math::try_into, stream::TryReadyExt},
};

use super::{
	MARKER,
	build::{Built, build_rooms},
	census::{Census, census},
	legacy::Legacy,
	sink::Count,
};
use crate::{Services, migrations::markers::present as stamped};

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

// The build holds its count until its stream ends, so the count comes back beside
// what the fold tallied.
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
		.ready_try_fold(survey, |estimate, (_, built)| Ok(with_build(estimate, built)))
		.await
}

fn with_build(
	estimate: Estimate,
	Built {
		skipped,
		unreadable,
		dropped,
		largest,
		current,
		..
	}: Built,
) -> Estimate {
	Estimate {
		largest_read: estimate.largest_read.max(largest),
		largest_state: estimate.largest_state.max(current),
		skipped: estimate.skipped.saturating_add(skipped.into()),
		unreadable: estimate.unreadable.saturating_add(unreadable),
		dropped: estimate.dropped.saturating_add(dropped),
		..estimate
	}
}
