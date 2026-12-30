//! Deletes a column's rows in bounded writes at startup.
//!
//! Each batch is written as it fills and one sync follows the last, so a clear
//! that fails part way leaves some batches deleted and is run again whole.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use tuwunel_core::{Err, Result, utils::TryReadyExt};
use tuwunel_database::{Database, Map, Txn};

use super::markers::{Marker, stamp as stamp_marker};
use crate::{Services, integrity::ScanExt};

const KEYS_PER_BATCH: usize = 64;

/// Deletes every row of a column in bounded writes, syncs once, then checks it
/// reads empty.
///
/// A column left partly cleared by a failed attempt is cleared again on retry.
///
/// # Errors
///
/// When a read or a write fails, or the column still holds a row.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn clear_column(services: &Services, column: &str) -> Result {
	let db = &services.db;
	let map = &db[column];

	map.raw_keys()
		.scanned(&services.server)
		.ready_try_fold((db.txn(), 0_usize), |batch, key| staged(db, map, batch, key))
		.await
		.and_then(|(txn, _)| txn.try_write())?;

	db.engine.sync()?;

	emptied(map, column).await
}

/// Clears a column of derived rows once, stamping `marker` after the clear.
///
/// The marker stays off when the scan fails, so the next start clears the
/// column again. A row written meanwhile may remain.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn clear_derived(services: &Services, column: &str, marker: &Marker) -> Result {
	let db = &services.db;
	let map = &db[column];

	map.clear().await?;
	stamp_marker(db, marker).await?;
	map.sort()
}

/// Checks that a cleared column reads empty.
///
/// Call it after the clear's final sync, so it reads what the clear made
/// durable.
///
/// # Errors
///
/// When the column still holds a row, or the read fails.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn emptied(map: &Arc<Map>, column: &str) -> Result {
	if !map.is_empty().await? {
		return Err!(Database("The column {column} still holds rows after it was cleared."));
	}

	Ok(())
}

fn staged(
	db: &Database,
	map: &Map,
	(txn, staged): (Txn, usize),
	key: &[u8],
) -> Result<(Txn, usize)> {
	let txn = removing(map, txn, key);

	match staged.saturating_add(1) {
		| KEYS_PER_BATCH => txn.try_write().map(|()| (db.txn(), 0)),
		| staged => Ok((txn, staged)),
	}
}

fn removing(map: &Map, mut txn: Txn, key: &[u8]) -> Txn {
	txn.del_raw(map, key);
	txn
}
