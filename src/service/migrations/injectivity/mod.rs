//! Repair reported short-id residue while preserving unproven data.
//!
//! A database the superseded repair settled is repaired only when its short-id
//! families disagree. A versioned record distinguishes a verified clean
//! completion, one that left residue, and a settlement whose families agree.
//! Legacy markers are kept present so older binaries skip their superseded
//! repair.

mod seen;

use futures::TryStreamExt;
use tuwunel_core::{Result, utils::IterStream, warn};
use tuwunel_database::Database;

pub(crate) use self::seen::MARKER;
use self::seen::{repair, run, settle, stamp};
use super::{
	manifold, marker_present,
	markers::{
		COMPATIBLE, Marker, get as marker_payload, present as stamped, stamp as stamp_marker,
	},
};
use crate::Services;

pub(crate) const SUPERSEDED: &Marker = &Marker::new("fix_short_injectivity", COMPATIBLE);
pub(crate) const CACHE_CLEARED: &Marker = &Marker::new("clear_auth_chain_cache", COMPATIBLE);
const LEGACY: [&Marker; 2] = [SUPERSEDED, CACHE_CLEARED];

/// Records a fresh database without scanning its populations.
///
/// The versioned record is written and synced fallibly, so a failed write or
/// sync never certifies it. Legacy markers for older binaries follow only a
/// certified record, so a database whose stamp fails stays eligible on the next
/// start.
///
/// # Errors
///
/// Returns the error of a legacy marker's stamp, which runs only after the
/// record is certified.
pub(super) async fn mark_clean(services: &Services) -> Result {
	let db = &services.db;

	if stamp(db).await.is_none() {
		return Ok(());
	}

	LEGACY
		.into_iter()
		.try_stream()
		.try_for_each(|marker| stamp_marker(db, marker))
		.await
}

/// Repairs an eligible database without making repair failures fatal to startup.
///
/// A database the superseded repair settled has its short-id families checked
/// once instead, and is repaired only when they disagree. Read-only opens are
/// skipped, and an outcome is recorded only once it is durable. Legacy markers
/// wait for that record, so a database whose attempt ends without one stays
/// eligible on the next start.
///
/// The state migration's marker chooses what the check and the repair read: the
/// legacy snapshots before it, the state manifold's cells after.
///
/// # Errors
///
/// When that marker cannot be read, since neither reading would then be safe.
pub(super) async fn fix(services: &Services) -> Result {
	let db = &services.db;
	let migrated = marker_present(services, manifold::MARKER).await?;

	if settled_before(db).await && settle(services, migrated).await {
		return Ok(());
	}

	run(db, async || {
		services.server.progress.begin(MARKER.name);
		repair(services, migrated).await
	})
	.await;

	if stamped(db, MARKER).await.unwrap_or_default() {
		stamp_legacy(services).await;
	}

	Ok(())
}

/// Whether the superseded repair settled this database before this one ran.
///
/// The settled form is the superseded marker's empty value beside a recorded
/// auth chain cache clear; without the clear, the full repair runs and clears
/// the cache. A decline record, an absent marker or a failed read leaves the
/// database eligible, and a recorded outcome is left for the runner to honor. A
/// build that stamped the legacy markers before attempting this repair leaves
/// the same form when its attempt ended early, and nothing tells the two apart.
async fn settled_before(db: &Database) -> bool {
	matches!(stamped(db, MARKER).await, Ok(false))
		&& matches!(stamped(db, CACHE_CLEARED).await, Ok(true))
		&& matches!(marker_payload(db, SUPERSEDED).await, Ok(Some(payload)) if payload.is_empty())
}

/// Writes each absent legacy marker so a rollback never reruns the old repair.
///
/// Releases before this repair gate their own scan on the marker's presence
/// alone. Existing values, decline records included, are kept, and a failed
/// read never counts as absence. A stamp that returns an error is logged, and
/// the marker stays absent for the next start.
async fn stamp_legacy(services: &Services) {
	let db = &services.db;

	if db.engine.is_read_only() {
		return;
	}

	for marker in LEGACY {
		stamp_absent(db, marker).await;
	}
}

async fn stamp_absent(db: &Database, marker: &Marker) {
	if !matches!(stamped(db, marker).await, Ok(false)) {
		return;
	}

	stamp_marker(db, marker)
		.await
		.inspect_err(|error| warn!(%marker, %error, "Legacy injectivity marker failed to stamp"))
		.ok();
}
