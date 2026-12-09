use tuwunel_core::{Result, debug, info, utils::TryReadyExt, warn};
use tuwunel_database::{Cork, Database, KeyBuf, Map, SEP};

use super::{
	markers::{self, Marker},
	tally::{Outcome, Tally},
};
use crate::{
	Services,
	integrity::readreceiptid_readreceipt::{Finding, scan},
};

/// Stamped once every receipt naming a thread outside its key has been moved
/// under it.
///
/// A key the walk cannot read does not hold it back, so a damaged row is left to
/// the check rather than retried at every start.
pub(crate) const MARKER: &Marker = &Marker::new("rekey_threaded_receipts", markers::COMPATIBLE);

/// The totals of the walk so far, and the cork its first move took.
///
/// The cork stays open to the end of the walk, so the moves are synced at once.
type Pass = (Tally, Option<Cork>);

/// Moves each receipt that names a thread under a key ending at its user to the
/// key its thread's receipts take.
///
/// A later receipt of that thread then replaces it, and an unthreaded one leaves
/// it. The row's shape decides, whichever server stored it, so the walk itself is
/// the trigger. A database with no such row pays one walk and takes no cork. A
/// key that cannot be read is skipped and logged, and the step still stamps.
pub(super) async fn migrate(services: &Services) -> Result {
	let db = &services.db;
	let receipts = &db["readreceiptid_readreceipt"];
	let (tally, cork) = scan(services)
		.ready_try_fold((Tally::default(), None), |pass, finding| {
			Ok(repair(db, receipts, pass, finding))
		})
		.await?;

	drop(cork);

	if tally.repaired > 0 || tally.skipped > 0 {
		info!(
			rekeyed = %tally.repaired,
			skipped = %tally.skipped,
			"Moved receipts naming a thread under their thread's key"
		);
	}

	Ok(())
}

/// Acts on one finding of the walk; only a receipt to move takes the cork.
///
/// A repeated row is the duplicate repair's, so it is passed over.
fn repair(db: &Database, receipts: &Map, (tally, cork): Pass, finding: Finding) -> Pass {
	match finding {
		| Finding::Repeated { .. } => (tally, cork),
		| Finding::Unparsable { key } => {
			warn!(key = %key.escape_ascii(), "A receipt key could not be read");

			(tally.record(Outcome::Skipped), cork)
		},
		| Finding::Unkeyed { key, value, room_id, user_id, thread } => {
			debug!(%room_id, %user_id, %thread, "Moving a receipt under its thread's key");

			let cork = cork.unwrap_or_else(|| db.cork_and_sync()).into();

			(tally.record(rekey(receipts, key, &value, &thread)), cork)
		},
	}
}

/// Moves one receipt under its thread's key.
///
/// The insert comes first, so a stop between the two writes leaves the old row
/// to move again on the next start, the marker being stamped only once the walk
/// ends.
fn rekey(receipts: &Map, key: KeyBuf, value: &[u8], thread: &str) -> Outcome {
	let stored_len = key.len();
	let key = thread_key(key, thread);

	receipts.insert(&key, value);
	receipts.remove(&key[..stored_len]);

	Outcome::Repaired
}

/// Appends the thread to a stored key, as the writer keys a receipt of that
/// thread.
///
/// The thread follows as one more record and the count before it is kept, so
/// the receipt keeps its stream position.
fn thread_key(mut key: KeyBuf, thread: &str) -> KeyBuf {
	key.reserve(thread.len().saturating_add(1));
	key.push(SEP);
	key.extend_from_slice(thread.as_bytes());
	key
}
