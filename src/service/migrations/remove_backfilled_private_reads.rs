use tuwunel_core::{Result, debug, info, utils::TryReadyExt, warn};
use tuwunel_database::{Cork, Database, Map};

use super::{
	markers::{self, Marker},
	tally::{Outcome, Tally},
};
use crate::{
	Services,
	integrity::roomuserid_privateread::{Finding, scan},
};

/// Stamped once every private read marker at a backfilled position has been
/// removed.
///
/// A value too short to read does not hold it back, so a damaged row is left to
/// the check rather than retried at every start.
pub(crate) const MARKER: &Marker =
	&Marker::new("remove_backfilled_private_reads", markers::COMPATIBLE);

/// The totals of the walk so far, and the cork its first removal took.
///
/// The cork stays open to the end of the walk, so the removals are synced at once.
type Pass = (Tally, Option<Cork>);

/// Removes each private read marker stored at a backfilled position.
///
/// No writer here stores one. A foreign database stores a marker on a backfilled
/// event as the bits of its negative count. Read as unsigned, that outranks every
/// position assigned here, so the marker never serves and refuses every later
/// one. Once removed, it stays unset until the user's next read. A value too
/// short to read is left, counted and logged, and the step still stamps.
pub(super) async fn migrate(services: &Services) -> Result {
	let db = &services.db;
	let reads = &db["roomuserid_privateread"];
	let (tally, cork) = scan(services)
		.ready_try_fold((Tally::default(), None), |pass, finding| {
			Ok(repair(db, reads, pass, finding))
		})
		.await?;

	drop(cork);

	if tally.removed > 0 || tally.skipped > 0 {
		info!(
			removed = %tally.removed,
			skipped = %tally.skipped,
			"Removed private read markers at backfilled positions"
		);
	}

	Ok(())
}

/// Acts on one finding of the walk; only a marker to remove takes the cork.
///
/// The sync gate is left alone: a removed marker named no event, so no client
/// was ever served it.
fn repair(db: &Database, reads: &Map, (tally, cork): Pass, finding: Finding) -> Pass {
	match finding {
		| Finding::Backfilled { key, position } =>
			remove(db, reads, (tally, cork), &key, position),
		| Finding::Unparsable { key } => {
			warn!(key = %key.escape_ascii(), "A private read marker could not be read");

			(tally.record(Outcome::Skipped), cork)
		},
	}
}

/// Removes one marker, taking the cork if the walk has none yet.
fn remove(db: &Database, reads: &Map, (tally, cork): Pass, key: &[u8], position: u64) -> Pass {
	debug!(key = %key.escape_ascii(), position, "Removing a backfilled private read marker");

	let cork = cork.unwrap_or_else(|| db.cork_and_sync()).into();

	reads.remove(key);

	(tally.record(Outcome::Removed), cork)
}
