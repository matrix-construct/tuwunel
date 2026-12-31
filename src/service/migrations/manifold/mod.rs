//! Moves each room's state from the legacy compressed snapshots into the state
//! manifold's maps.
//!
//! The census reads every snapshot reference and files each referenced snapshot
//! under the room its root layer's create event names; the legacy reader gives
//! each snapshot's state as manifold cells, and the builder writes each room's
//! versions into a sink.

pub mod build;
pub mod census;
pub mod estimate;
pub mod legacy;
mod publish;
pub mod sink;
#[cfg(test)]
mod tests;

use std::{ops::Not, time::Instant};

use futures::{Stream, TryFutureExt, future::try_join3};
use ruma::RoomId;
use tuwunel_core::{
	Err, Result, boxed, info,
	utils::{BoolExt, TryReadyExt},
};

use self::{
	build::{Built, Head, build_rooms},
	census::{Census, census},
	legacy::{Legacy, SHORTSTATEKEY, STATEDIFF, STATEKEY},
	publish::{clear, commit, read_back_rooms},
	sink::Stage,
};
use super::{
	marker_present,
	markers::{Class, Marker, Storage, present as stamped, storage as marker_storage},
};
use crate::Services;

/// The state migration's marker.
///
/// It is incompatible, so a release before the migration refuses a database
/// carrying it.
pub(crate) const MARKER: &Marker = &Marker::new("migrate_state_manifold", Class::Incompatible);

/// The legacy state columns the migration reads: the snapshots and both
/// dictionaries.
const REQUIRED: [&str; 3] = [STATEDIFF, STATEKEY, SHORTSTATEKEY];

/// The legacy state columns every start must find, the digests last, which the
/// migration never reads.
const SOURCES: [&str; 4] = [STATEDIFF, STATEKEY, SHORTSTATEKEY, DIGESTS];

const DIGESTS: &str = "statehash_shortstatehash";

const POINTERS: &str = "roomid_shortstatehash";

/// The version the last releases before the state migration record.
///
/// An aborted step says by it whether the release a database came from still
/// opens it.
pub(super) const LEGACY_VERSION: u64 = 17;

/// The database version a migrated database records; no later build refuses a
/// database by number.
pub(crate) const VERSION: u64 = u64::MAX;

/// What building every room wrote and left out, summed for the step's log.
#[derive(Default)]
struct Totals<'a> {
	/// Each room with a head, and its head, for the read-back.
	heads: Vec<(&'a RoomId, Head)>,
	rooms: u64,
	chain: u64,
	detours: u64,
	unreadable: u64,
	dropped: u64,
	skipped: u64,
}

/// Moves every room's state from the legacy snapshots into the state manifold.
///
/// A one-time startup step: it clears the state maps, builds every room from
/// the snapshots something still references, syncs, and reads each room's
/// state back against its snapshot, then publishes every room in one synced
/// write. Any difference returns an error with nothing published. The caller
/// runs it only while the step's marker is absent: on a migrated database it
/// would clear the copies the published pointers name.
///
/// # Errors
///
/// When a read fails, a room reads back differently, a write is refused, or
/// the server is stopping.
// size firewall: the future holds the census, the reader and the build
#[boxed]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn migrate(services: &Services) -> Result {
	let started = entered(services, "clear state");

	clear(services).await?;
	info!(elapsed = ?started.elapsed(), "Cleared the state maps.");

	let started = entered(services, "census");
	let legacy = Legacy::open(services).await?;
	let census = census(services, &legacy).await?;

	let snapshots = census
		.rooms
		.values()
		.map(|room| room.handles.len())
		.fold(0_usize, usize::saturating_add);

	info!(
		rooms = census.rooms.len(),
		snapshots,
		layers = census.layers,
		elapsed = ?started.elapsed(),
		"Took the census of the legacy room state."
	);

	let started = entered(services, "build");
	let (totals, rows) = built(services, &legacy, &census, Stage::new(services)).await?;

	info!(
		rooms = totals.rooms,
		chain = totals.chain,
		detours = totals.detours,
		rows,
		elapsed = ?started.elapsed(),
		"Built every room's migrated state."
	);

	let started = entered(services, "sync");

	services.db.engine.sync()?;
	info!(elapsed = ?started.elapsed(), "Synced the migrated state.");

	let started = entered(services, "read back");
	let unread = read_back_rooms(services, &legacy, &totals.heads).await?;

	info!(
		rooms = totals.heads.len(),
		elapsed = ?started.elapsed(),
		"Read every migrated room back."
	);

	left_out(&totals, &census, unread);

	let started = entered(services, "commit");
	let repointed = commit(services, &totals.heads).await?;

	info!(repointed, elapsed = ?started.elapsed(), "Published the migrated state.");

	Ok(())
}

fn entered(services: &Services, phase: &'static str) -> Instant {
	services.server.progress.enter(phase);
	Instant::now()
}

async fn built<'a>(
	services: &Services,
	legacy: &Legacy,
	census: &'a Census,
	mut stage: Stage<'_>,
) -> Result<(Totals<'a>, u64)> {
	let totals = totalled(services, build_rooms(legacy, census, &mut stage)).await?;

	Ok((totals, stage.rows()))
}

// A stop request ends the build at a room boundary.
async fn totalled<'a, Rooms>(services: &Services, rooms: Rooms) -> Result<Totals<'a>>
where
	Rooms: Stream<Item = Result<(&'a RoomId, Built)>> + Send,
{
	rooms
		.ready_try_fold_default(|totals: Totals<'a>, (room_id, built)| {
			services
				.server
				.check_running()
				.map(|()| totals.add(room_id, built))
		})
		.await
}

impl<'a> Totals<'a> {
	fn add(
		mut self,
		room_id: &'a RoomId,
		Built {
			head,
			skipped,
			chain,
			detours,
			unreadable,
			dropped,
			..
		}: Built,
	) -> Self {
		self.heads
			.extend(head.map(|head| (room_id, head)));

		Self {
			rooms: self.rooms.saturating_add(1),
			chain: self.chain.saturating_add(chain),
			detours: self.detours.saturating_add(detours),
			unreadable: self.unreadable.saturating_add(unreadable),
			dropped: self.dropped.saturating_add(dropped),
			skipped: self.skipped.saturating_add(skipped.into()),
			..self
		}
	}
}

// Legacy state the migration could not carry is counted and reported, never an
// abort; there is nothing to repair, so the line is not a warning.
fn left_out(totals: &Totals<'_>, census: &Census, unread: u64) {
	let Totals { unreadable, dropped, skipped, .. } = *totals;
	let Census { unplaced, damaged, .. } = *census;
	let total = [unreadable, dropped, skipped, unplaced, damaged, unread]
		.into_iter()
		.fold(0_u64, u64::saturating_add);

	info!(
		total,
		unreadable,
		dropped,
		skipped,
		unplaced,
		damaged,
		unread,
		"Counted the legacy room state the migration left out."
	);
}

/// Refuses a start that skips migrations while this database's state migration
/// is pending.
///
/// Only a writable start that migrates runs the step, and until one has, the
/// state maps hold no room.
///
/// # Errors
///
/// When the migration's marker is absent, or reading it fails.
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "startup refuses through it once the state migration joins the ladder"
	)
)]
pub(crate) async fn check_pending(services: &Services) -> Result {
	if !marker_present(services, MARKER).await? {
		return Err!(Config(
			"database_migrations",
			"The state migration is pending. Start once writable with database_migrations \
			 enabled, then the setting may be disabled again; a read-only start cannot run it."
		));
	}

	Ok(())
}

/// Refuses a database that lost a legacy state column before its state
/// migrated, or that lost its markers after it migrated.
///
/// A column this start did not find before it opened or repaired the database
/// was lost whole. A required column holding no row while a room points at a
/// state was lost, whatever the open found. Either way startup ends here,
/// before the migration runs, rather than publish rooms without their state.
///
/// # Errors
///
/// When a column was lost, when the markers are namespaced without this step's,
/// or when reading a marker or a column fails.
pub async fn backstop(services: &Services) -> Result {
	let db = &services.db;

	if stamped(db, MARKER).await? {
		return Ok(());
	}

	if marker_storage(db).await? == Storage::Namespace {
		return Err!(Database(
			"This database's migration markers are namespaced, but the state migration's marker \
			 {MARKER} is missing, so its marker column was lost or damaged. Restore the \
			 database from a backup; the state migration has not run on this start."
		));
	}

	let listed = SOURCES.map(|name| db.engine.existed_before_open(name));

	if let Some(name) = missing(SOURCES, listed) {
		return refusal(name);
	}

	if !has_row(services, POINTERS).await? {
		return Ok(());
	}

	let (statediff, statekey, shortstatekey) = try_join3(
		has_row(services, STATEDIFF),
		has_row(services, STATEKEY),
		has_row(services, SHORTSTATEKEY),
	)
	.await?;

	missing(REQUIRED, [statediff, statekey, shortstatekey]).map_or(Ok(()), refusal)
}

fn missing<const N: usize>(names: [&'static str; N], found: [bool; N]) -> Option<&'static str> {
	names
		.into_iter()
		.zip(found)
		.find_map(|(name, found)| found.is_false().then_some(name))
}

fn refusal(name: &str) -> Result {
	Err!(Database(
		"The legacy state column {name} was lost before this database's state migrated. Restore \
		 the database from a backup taken before the loss; the state migration has not run."
	))
}

/// Reports whether a column holds a row.
///
/// An absent column holds none; a failed read is returned.
pub(super) async fn has_row(services: &Services, name: &str) -> Result<bool> {
	let Some(map) = services.db.open_cf(name)? else {
		return Ok(false);
	};

	map.is_empty().map_ok(Not::not).await
}
