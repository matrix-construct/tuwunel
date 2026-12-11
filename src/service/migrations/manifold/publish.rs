//! Clears the state maps, then reads each migrated room back against its
//! legacy snapshot.

#[cfg(test)]
mod tests;

use futures::{FutureExt, TryFutureExt, TryStreamExt};
use ruma::RoomId;
use tuwunel_core::{
	Error, Result, err,
	itertools::{EitherOrBoth, Itertools},
	utils::IterStream,
};
use tuwunel_database::Deserialized;

use super::{
	LEGACY_VERSION,
	build::Head,
	legacy::{Cells, Legacy, Snapshot},
};
use crate::{
	Services,
	migrations::{FOREIGN_LINEAGE_MARKER, clear::clear_column, markers::foreign_present},
	rooms::manifold::key::encoded_cmp,
};

type Heads<'a> = [(&'a RoomId, Head)];

/// The state maps the migration writes.
const MAPS: [&str; 4] = [
	"roomcellposition_shorteventid",
	"roomgroupcellposition_shorteventid",
	"roomposition_changedcells",
	"shortstatehash_statemeta",
];

const UNPUBLISHED: &str =
	"No room points at migrated state, and the version and the markers are as they were.";

const ROLLS_BACK: &str = "The release this database came from still opens it.";

const RESTORE_BACKUP: &str = "Earlier startup steps have changed this database for this server, \
                              so going back needs the backup taken before the upgrade.";

const EARLIER_STEPS: &str = "Startup steps before the migration may already have written, and \
                             the migration advanced the global counter.";

/// What reading one migrated room back found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReadBack {
	/// The migrated state reads as the snapshot.
	Matched,

	/// The snapshot no longer reads, so nothing was compared.
	Unreadable,
}

enum Abort {
	Unresolved,
	Differing(usize),
	Unread(Error),
}

/// Clears every state map, so nothing an earlier attempt left survives.
///
/// Each map is checked empty after its clear is synced.
///
/// # Errors
///
/// When a read or a write fails, or a map still holds a row.
pub(super) async fn clear(services: &Services) -> Result {
	MAPS.into_iter()
		.try_stream()
		.try_for_each(|column| clear_column(services, column))
		.await
}

/// Reads every migrated room back against its snapshot, and counts the rooms
/// whose snapshot no longer reads.
///
/// Rooms are read one after another, so the step holds one room's state at a
/// time.
///
/// # Errors
///
/// When a room reads back differently, its version does not resolve, a read
/// fails, or the server is stopping.
pub(super) async fn read_back_rooms(
	services: &Services,
	legacy: &Legacy,
	heads: &Heads<'_>,
) -> Result<u64> {
	heads
		.iter()
		.copied()
		.try_stream()
		.try_fold(0_u64, |unread, (room_id, head)| {
			counted(services, legacy, unread, room_id, head)
		})
		.await
}

// A stop request ends the read-back at a room boundary.
async fn counted(
	services: &Services,
	legacy: &Legacy,
	unread: u64,
	room_id: &RoomId,
	head: Head,
) -> Result<u64> {
	services.server.check_running()?;

	read_back(services, legacy, room_id, head)
		.map_ok(|read| unread.saturating_add(u64::from(read == ReadBack::Unreadable)))
		.await
}

/// Reads a room's migrated state back and compares it, cell by cell, with its
/// legacy snapshot.
///
/// A snapshot that no longer reads is reported as unreadable, not compared.
///
/// # Errors
///
/// When the two readings differ, the version does not resolve, or a read
/// fails.
async fn read_back(
	services: &Services,
	legacy: &Legacy,
	room_id: &RoomId,
	head: Head,
) -> Result<ReadBack> {
	compared(services, legacy, head)
		.or_else(|abort| aborted(services, room_id, head, abort).map(Err))
		.await
}

async fn compared(
	services: &Services,
	legacy: &Legacy,
	Head { version, snapshot }: Head,
) -> Result<ReadBack, Abort> {
	let Snapshot { state, .. } = legacy.full_state(snapshot).await?;
	let Some(cells) = state else {
		return Ok(ReadBack::Unreadable);
	};

	let migrated = services
		.manifold
		.resolve(version)
		.await?
		.ok_or(Abort::Unresolved)?;

	let migrated: Cells = services
		.manifold
		.version_full(&migrated)
		.try_collect()
		.await?;

	match differing(&cells, &migrated) {
		| 0 => Ok(ReadBack::Matched),
		| differing => Err(Abort::Differing(differing)),
	}
}

// Cells one side holds alone, or both hold with different events.
fn differing(snapshot: &Cells, migrated: &Cells) -> usize {
	snapshot
		.iter()
		.merge_join_by(migrated, |(a, _), (b, _)| encoded_cmp(a, b))
		.filter(|cell| !matches!(cell, EitherOrBoth::Both((_, a), (_, b)) if a == b))
		.count()
}

async fn aborted(
	services: &Services,
	room_id: &RoomId,
	Head { version, snapshot }: Head,
	abort: Abort,
) -> Error {
	let rollback = rollback(services).await;

	match abort {
		| Abort::Unresolved => err!(Database(
			"State migration found no migrated state for room {room_id} at {version} to read \
			 back against its snapshot {snapshot}. {UNPUBLISHED} {rollback} {EARLIER_STEPS}"
		)),
		| Abort::Differing(differing) => err!(Database(
			"State migration read back room {room_id} at {version} with {differing} cells \
			 differing from its snapshot {snapshot}. {UNPUBLISHED} {rollback} {EARLIER_STEPS}"
		)),
		| Abort::Unread(error) => err!(Database(
			"State migration could not read room {room_id} back at {version} against its \
			 snapshot {snapshot}: {error}. {UNPUBLISHED} {rollback} {EARLIER_STEPS}"
		)),
	}
}

// Words how to return to the release a database came from, by its lineage.
async fn rollback(services: &Services) -> &'static str {
	let version = services
		.globals
		.db
		.database_version_record()
		.await
		.deserialized();

	let foreign = foreign_present(&services.db, FOREIGN_LINEAGE_MARKER).await;

	rollback_by(version, foreign)
}

// Only the commit deletes the lineage key, so a store holding it still opens in its release.
// A store above the legacy version without it came from another server, now named here.
fn rollback_by(version: Result<u64>, foreign: Result<bool>) -> &'static str {
	match (version, foreign) {
		| (_, Ok(true)) => ROLLS_BACK,
		| (Ok(version), Ok(false)) if version <= LEGACY_VERSION => ROLLS_BACK,
		| _ => RESTORE_BACKUP,
	}
}

impl From<Error> for Abort {
	fn from(error: Error) -> Self { Self::Unread(error) }
}
