use futures::TryStreamExt;
use tuwunel_core::{
	Result, info,
	utils::{IterStream, TryReadyExt},
	warn,
};
use tuwunel_database::{Json, Map};

use super::tally::{Outcome, Tally};
use crate::{
	Services,
	integrity::moderation::{Entry, Source, entries, sources},
};

/// Copies foreign suspension and lock columns into tuwunel's own.
///
/// Startup runs it once under its marker, because local administration writes
/// the same columns afterward and a second copy would undo an unsuspension or
/// unlock made here. The source columns are read, never removed, and a source
/// column the database lacks copies nothing.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn migrate(services: &Services) -> Result {
	sources(services)
		.stream()
		.try_for_each(async |source| copy(services, &source).await)
		.await
}

/// Copies every active entry of one foreign column into its target.
///
/// Each entry is written whatever the target holds, so the copy reads nothing
/// but the foreign column; the moderation check verifies the result apart. An
/// entry that does not decode is skipped and logged with its key.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn copy(services: &Services, source: &Source) -> Result {
	let db = &services.db;
	let target = &db[source.target];
	let cork = db.cork_and_sync();

	let tally = entries(services, source)
		.ready_try_fold(Tally::default(), |tally, entry| {
			Ok(tally.record(write(target, source.name, entry)))
		})
		.await?;

	drop(cork);

	match tally.skipped {
		| 0 => info!(
			copied = %tally.repaired,
			source = %source.name,
			"Imported moderation entries"
		),
		| _ => warn!(
			copied = %tally.repaired,
			skipped = %tally.skipped,
			source = %source.name,
			"Imported moderation entries; some skipped"
		),
	}

	Ok(())
}

fn write(target: &Map, source: &str, entry: Entry) -> Outcome {
	match entry {
		| Entry::Active { key, moderation } => {
			target.raw_put(&key, Json(moderation));

			Outcome::Repaired
		},
		| Entry::Unparsable { key, error } => {
			warn!(
				%source,
				key = %key.escape_ascii(),
				%error,
				"skipping a moderation entry that does not decode"
			);

			Outcome::Skipped
		},
	}
}
